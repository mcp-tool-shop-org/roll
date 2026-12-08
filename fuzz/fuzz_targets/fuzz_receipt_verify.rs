#![no_main]

use libfuzzer_sys::fuzz_target;
use roll_core::verify_receipt_json;

const MAX_INPUT_BYTES: usize = 64 * 1024;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT_BYTES {
        return;
    }
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };

    let _ = verify_receipt_json(text);
});
