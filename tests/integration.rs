use std::collections::HashMap;
use std::io::Write;
use std::process::Command;

fn run_engine(csv_input: &str) -> (String, String) {
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(csv_input.as_bytes()).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_payments_engine"))
        .arg(tmp.path())
        .output()
        .unwrap();

    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    (stdout, stderr)
}

/// Parse CSV output into a map of client_id -> (available, held, total, locked)
fn parse_accounts(stdout: &str) -> HashMap<u16, (String, String, String, bool)> {
    let mut reader = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_reader(stdout.as_bytes());

    let mut accounts = HashMap::new();
    for result in reader.records() {
        let record = result.unwrap();
        let client: u16 = record[0].parse().unwrap();
        let available = record[1].to_string();
        let held = record[2].to_string();
        let total = record[3].to_string();
        let locked: bool = record[4].parse().unwrap();
        accounts.insert(client, (available, held, total, locked));
    }
    accounts
}

#[test]
fn spec_example() {
    let input = "\
type, client, tx, amount
deposit, 1, 1, 1.0
deposit, 2, 2, 2.0
deposit, 1, 3, 2.0
withdrawal, 1, 4, 1.5
withdrawal, 2, 5, 3.0
";
    let (stdout, stderr) = run_engine(input);
    assert!(stderr.contains("insufficient funds"), "stderr: {stderr}");

    let accounts = parse_accounts(&stdout);
    assert_eq!(accounts.len(), 2);

    let (avail, held, total, locked) = &accounts[&1];
    assert_eq!(avail, "1.5000");
    assert_eq!(held, "0.0000");
    assert_eq!(total, "1.5000");
    assert!(!locked);

    let (avail, held, total, locked) = &accounts[&2];
    assert_eq!(avail, "2.0000");
    assert_eq!(held, "0.0000");
    assert_eq!(total, "2.0000");
    assert!(!locked);
}

#[test]
fn dispute_resolve_flow() {
    let input = "\
type,client,tx,amount
deposit,1,1,50.0
dispute,1,1,
resolve,1,1,
";
    let (stdout, _) = run_engine(input);
    let accounts = parse_accounts(&stdout);

    let (avail, held, total, locked) = &accounts[&1];
    assert_eq!(avail, "50.0000");
    assert_eq!(held, "0.0000");
    assert_eq!(total, "50.0000");
    assert!(!locked);
}

#[test]
fn dispute_chargeback_flow() {
    let input = "\
type,client,tx,amount
deposit,1,1,30.0
dispute,1,1,
chargeback,1,1,
";
    let (stdout, _) = run_engine(input);
    let accounts = parse_accounts(&stdout);

    let (avail, held, total, locked) = &accounts[&1];
    assert_eq!(avail, "0.0000");
    assert_eq!(held, "0.0000");
    assert_eq!(total, "0.0000");
    assert!(locked);
}

#[test]
fn chargeback_freezes_further_deposits() {
    let input = "\
type,client,tx,amount
deposit,1,1,10.0
dispute,1,1,
chargeback,1,1,
deposit,1,2,100.0
";
    let (stdout, stderr) = run_engine(input);
    assert!(stderr.contains("frozen"), "stderr: {stderr}");

    let accounts = parse_accounts(&stdout);
    let (_, _, total, locked) = &accounts[&1];
    assert_eq!(total, "0.0000");
    assert!(locked);
}

#[test]
fn whitespace_tolerance() {
    let input = "type ,  client ,  tx ,  amount\n  deposit ,  1 ,  1 ,  5.5555\n";
    let (stdout, _) = run_engine(input);
    let accounts = parse_accounts(&stdout);

    let (avail, _, _, _) = &accounts[&1];
    assert_eq!(avail, "5.5555");
}

#[test]
fn malformed_rows_skipped() {
    let input = "\
type,client,tx,amount
deposit,1,1,10.0
not_a_type,1,2,5.0
deposit,1,3,20.0
";
    let (stdout, stderr) = run_engine(input);
    assert!(
        stderr.contains("skipping malformed row"),
        "stderr: {stderr}"
    );

    let accounts = parse_accounts(&stdout);
    let (avail, _, total, _) = &accounts[&1];
    assert_eq!(avail, "30.0000");
    assert_eq!(total, "30.0000");
}

#[test]
fn negative_total_after_chargeback_on_withdrawn_funds() {
    let input = "\
type,client,tx,amount
deposit,1,1,100.0
withdrawal,1,2,80.0
dispute,1,1,
chargeback,1,1,
";
    let (stdout, _) = run_engine(input);
    let accounts = parse_accounts(&stdout);

    let (avail, held, total, locked) = &accounts[&1];
    assert_eq!(avail, "-80.0000");
    assert_eq!(held, "0.0000");
    assert_eq!(total, "-80.0000");
    assert!(locked);
}
