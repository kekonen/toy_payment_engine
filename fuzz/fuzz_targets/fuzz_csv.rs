#![no_main]

use libfuzzer_sys::fuzz_target;

use payments_engine::engine::Engine;
use payments_engine::transaction::TransactionRecord;

fuzz_target!(|data: &[u8]| {
    let mut reader = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .flexible(true)
        .from_reader(data);

    let mut engine = Engine::new();

    for result in reader.deserialize::<TransactionRecord>() {
        if let Ok(record) = result {
            let _ = engine.process(record);
        }
    }

    // Verify invariant survived arbitrary input
    for account in engine.accounts() {
        assert_eq!(account.total, account.available + account.held);
    }
});
