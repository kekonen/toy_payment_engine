//! Ultra-optimized payments engine.
//!
//! Same semantics as the standard engine, but trades generality for speed:
//! - i64 fixed-point arithmetic (4dp) instead of rust_decimal (128-bit)
//! - Flat [Account; 65536] array indexed by u16 client ID (no hashing)
//! - FxHashMap for transaction storage (faster integer hashing)
//! - Manual CSV parsing (no serde overhead)
//! - Entire file read upfront + BufWriter output

use std::io::{self, BufWriter, Write};
use std::process;

use rustc_hash::{FxHashMap, FxHashSet};

const SCALE: i64 = 10_000;

#[derive(Clone)]
struct Account {
    available: i64,
    held: i64,
    total: i64,
    locked: bool,
    exists: bool,
}

impl Default for Account {
    fn default() -> Self {
        Self {
            available: 0,
            held: 0,
            total: 0,
            locked: false,
            exists: false,
        }
    }
}

struct StoredTx {
    client: u16,
    amount: i64,
    status: u8,
}

const NONE: u8 = 0;
const DISPUTED: u8 = 1;
const RESOLVED: u8 = 2;
const CHARGED_BACK: u8 = 3;

#[derive(PartialEq)]
enum TxType {
    Deposit,
    Withdrawal,
    Dispute,
    Resolve,
    Chargeback,
}

fn main() {
    let path = std::env::args().nth(1).unwrap_or_else(|| {
        eprintln!("usage: fast_engine <file>");
        process::exit(1);
    });

    let data = std::fs::read(&path).unwrap_or_else(|e| {
        eprintln!("failed to read {path}: {e}");
        process::exit(1);
    });

    let mut accounts = vec![Account::default(); 65536];
    let mut transactions: FxHashMap<u32, StoredTx> = FxHashMap::default();
    let mut seen_tx: FxHashSet<u32> = FxHashSet::default();

    // Skip header line.
    let start = find_byte(b'\n', &data).map(|p| p + 1).unwrap_or(data.len());

    let mut pos = start;
    while pos < data.len() {
        let line_end = find_byte(b'\n', &data[pos..])
            .map(|p| pos + p)
            .unwrap_or(data.len());
        let mut line = &data[pos..line_end];
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        pos = line_end + 1;

        if line.is_empty() {
            continue;
        }

        let mut fpos = 0;
        let type_field = next_field(line, &mut fpos);
        let client_field = next_field(line, &mut fpos);
        let tx_field = next_field(line, &mut fpos);
        let amount_field = next_field(line, &mut fpos);

        let Some(tx_type) = parse_type(type_field) else {
            continue;
        };
        let Some(client) = parse_u16(client_field) else {
            continue;
        };
        let Some(tx) = parse_u32(tx_field) else {
            continue;
        };

        match tx_type {
            TxType::Deposit => {
                let Some(amount) = parse_amount(amount_field) else {
                    continue;
                };
                if amount <= 0 {
                    continue;
                }
                if accounts[client as usize].locked {
                    continue;
                }
                if !seen_tx.insert(tx) {
                    continue;
                }

                let acc = &mut accounts[client as usize];
                let Some(new_available) = acc.available.checked_add(amount) else {
                    continue;
                };
                let Some(new_total) = acc.total.checked_add(amount) else {
                    continue;
                };
                acc.available = new_available;
                acc.total = new_total;
                acc.exists = true;

                transactions.insert(
                    tx,
                    StoredTx {
                        client,
                        amount,
                        status: NONE,
                    },
                );
            }
            TxType::Withdrawal => {
                let Some(amount) = parse_amount(amount_field) else {
                    continue;
                };
                if amount <= 0 {
                    continue;
                }
                let acc = &accounts[client as usize];
                if !acc.exists || acc.locked || acc.available < amount {
                    continue;
                }
                if !seen_tx.insert(tx) {
                    continue;
                }

                let acc = &mut accounts[client as usize];
                // checked_sub can't fail here: available >= amount >= 1, total >= available.
                acc.available -= amount;
                acc.total -= amount;
            }
            TxType::Dispute => {
                let Some(stored) = transactions.get(&tx) else {
                    continue;
                };
                if stored.client != client || stored.status != NONE {
                    continue;
                }
                let amount = stored.amount;

                let acc = &accounts[client as usize];
                let Some(new_available) = acc.available.checked_sub(amount) else {
                    continue;
                };
                let Some(new_held) = acc.held.checked_add(amount) else {
                    continue;
                };

                transactions.get_mut(&tx).unwrap().status = DISPUTED;
                let acc = &mut accounts[client as usize];
                acc.available = new_available;
                acc.held = new_held;
            }
            TxType::Resolve => {
                let Some(stored) = transactions.get(&tx) else {
                    continue;
                };
                if stored.client != client || stored.status != DISPUTED {
                    continue;
                }
                let amount = stored.amount;

                let acc = &accounts[client as usize];
                let Some(new_held) = acc.held.checked_sub(amount) else {
                    continue;
                };
                let Some(new_available) = acc.available.checked_add(amount) else {
                    continue;
                };

                transactions.get_mut(&tx).unwrap().status = RESOLVED;
                let acc = &mut accounts[client as usize];
                acc.held = new_held;
                acc.available = new_available;
            }
            TxType::Chargeback => {
                let Some(stored) = transactions.get(&tx) else {
                    continue;
                };
                if stored.client != client || stored.status != DISPUTED {
                    continue;
                }
                let amount = stored.amount;

                let acc = &accounts[client as usize];
                let Some(new_held) = acc.held.checked_sub(amount) else {
                    continue;
                };
                let Some(new_total) = acc.total.checked_sub(amount) else {
                    continue;
                };

                transactions.get_mut(&tx).unwrap().status = CHARGED_BACK;
                let acc = &mut accounts[client as usize];
                acc.held = new_held;
                acc.total = new_total;
                acc.locked = true;
            }
        }
    }

    let stdout = io::stdout().lock();
    let mut out = BufWriter::with_capacity(1 << 16, stdout);
    out.write_all(b"client,available,held,total,locked\n")
        .unwrap();

    for (id, acc) in accounts.iter().enumerate() {
        if acc.exists {
            write_u64(&mut out, id as u64);
            out.write_all(b",").unwrap();
            write_4dp(&mut out, acc.available);
            out.write_all(b",").unwrap();
            write_4dp(&mut out, acc.held);
            out.write_all(b",").unwrap();
            write_4dp(&mut out, acc.total);
            if acc.locked {
                out.write_all(b",true\n").unwrap();
            } else {
                out.write_all(b",false\n").unwrap();
            }
        }
    }
    out.flush().unwrap();
}

// --- Parsing helpers ---

#[inline]
fn find_byte(needle: u8, haystack: &[u8]) -> Option<usize> {
    haystack.iter().position(|&b| b == needle)
}

#[inline]
fn next_field<'a>(data: &'a [u8], pos: &mut usize) -> &'a [u8] {
    let start = *pos;
    while *pos < data.len() && data[*pos] != b',' {
        *pos += 1;
    }
    let field = &data[start..*pos];
    if *pos < data.len() {
        *pos += 1; // skip comma
    }
    trim_bytes(field)
}

#[inline]
fn trim_bytes(s: &[u8]) -> &[u8] {
    let start = s
        .iter()
        .position(|&b| b != b' ' && b != b'\t')
        .unwrap_or(s.len());
    let end = s
        .iter()
        .rposition(|&b| b != b' ' && b != b'\t')
        .map(|p| p + 1)
        .unwrap_or(start);
    &s[start..end]
}

#[inline]
fn parse_type(field: &[u8]) -> Option<TxType> {
    match field {
        b"deposit" => Some(TxType::Deposit),
        b"withdrawal" => Some(TxType::Withdrawal),
        b"dispute" => Some(TxType::Dispute),
        b"resolve" => Some(TxType::Resolve),
        b"chargeback" => Some(TxType::Chargeback),
        _ => None,
    }
}

#[inline]
fn parse_u16(s: &[u8]) -> Option<u16> {
    if s.is_empty() {
        return None;
    }
    let mut n: u32 = 0;
    for &b in s {
        n = n
            .checked_mul(10)?
            .checked_add((b.wrapping_sub(b'0')) as u32)?;
        if b < b'0' || b > b'9' {
            return None;
        }
    }
    u16::try_from(n).ok()
}

#[inline]
fn parse_u32(s: &[u8]) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let mut n: u64 = 0;
    for &b in s {
        n = n
            .checked_mul(10)?
            .checked_add((b.wrapping_sub(b'0')) as u64)?;
        if b < b'0' || b > b'9' {
            return None;
        }
    }
    u32::try_from(n).ok()
}

#[inline]
fn parse_amount(s: &[u8]) -> Option<i64> {
    if s.is_empty() {
        return None;
    }

    let dot_pos = find_byte(b'.', s);

    let (int_part, frac_part) = match dot_pos {
        Some(pos) => (&s[..pos], &s[pos + 1..]),
        None => (s, &[][..]),
    };

    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }

    let mut int_val: i64 = 0;
    for &b in int_part {
        if b < b'0' || b > b'9' {
            return None;
        }
        int_val = int_val.checked_mul(10)?.checked_add((b - b'0') as i64)?;
    }

    let mut frac_val: i64 = 0;
    for (i, &b) in frac_part.iter().enumerate() {
        if i >= 4 {
            break;
        }
        if b < b'0' || b > b'9' {
            return None;
        }
        frac_val = frac_val * 10 + (b - b'0') as i64;
    }
    // Pad to 4 decimal places.
    for _ in frac_part.len().min(4)..4 {
        frac_val *= 10;
    }

    int_val.checked_mul(SCALE)?.checked_add(frac_val)
}

// --- Output helpers ---

#[inline]
fn write_4dp(out: &mut impl Write, val: i64) {
    if val < 0 {
        out.write_all(b"-").unwrap();
        write_4dp_pos(out, (-val) as u64);
    } else {
        write_4dp_pos(out, val as u64);
    }
}

#[inline]
fn write_4dp_pos(out: &mut impl Write, val: u64) {
    let integer = val / SCALE as u64;
    let frac = val % SCALE as u64;
    // Fast path for small integers: avoid write! formatting overhead.
    let mut buf = [0u8; 32];
    let int_len = write_u64_to_buf(&mut buf, integer);
    out.write_all(&buf[..int_len]).unwrap();
    out.write_all(b".").unwrap();
    // Frac is 0..9999, always 4 digits with zero padding.
    let frac_bytes = [
        b'0' + (frac / 1000) as u8,
        b'0' + (frac / 100 % 10) as u8,
        b'0' + (frac / 10 % 10) as u8,
        b'0' + (frac % 10) as u8,
    ];
    out.write_all(&frac_bytes).unwrap();
}

#[inline]
fn write_u64(out: &mut impl Write, val: u64) {
    let mut buf = [0u8; 32];
    let len = write_u64_to_buf(&mut buf, val);
    out.write_all(&buf[..len]).unwrap();
}

#[inline]
fn write_u64_to_buf(buf: &mut [u8; 32], val: u64) -> usize {
    if val == 0 {
        buf[0] = b'0';
        return 1;
    }
    let mut v = val;
    let mut pos = 0;
    while v > 0 {
        buf[pos] = b'0' + (v % 10) as u8;
        v /= 10;
        pos += 1;
    }
    buf[..pos].reverse();
    pos
}
