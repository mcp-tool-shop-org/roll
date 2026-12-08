#![no_main]

use libfuzzer_sys::fuzz_target;
use roll_core::{
    MAX_CANONICAL_EXPRESSION_BYTES, RollAddress, SeedMaterial, evaluate_addressed, parse,
    to_canonical_receipt_json, verify_receipt, verify_receipt_json,
};

const MAX_INPUT_BYTES: usize = 4096;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT_BYTES {
        return;
    }
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };

    if let Ok(expr) = parse(input) {
        let canonical = expr.to_canonical_string();
        assert!(canonical.len() <= MAX_CANONICAL_EXPRESSION_BYTES);

        let addr = RollAddress::new(SeedMaterial::Int64(42), 0, "fuzz", "target", 0);
        if let Ok((_outcome, receipt)) = evaluate_addressed(&expr, &addr) {
            verify_receipt(&receipt).expect("fresh receipt from evaluate_addressed must verify");
            let json = to_canonical_receipt_json(&receipt);
            verify_receipt_json(&json).expect("canonical receipt JSON must verify");
        }
    }
});
