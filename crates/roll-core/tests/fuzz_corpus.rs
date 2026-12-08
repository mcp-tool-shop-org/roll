#![forbid(unsafe_code)]

use roll_core::{
    MAX_CANONICAL_EXPRESSION_BYTES, MAX_EXPRESSION_BYTES, RollAddress, SeedMaterial, analyze,
    evaluate_addressed, parse, to_canonical_receipt_json, verify_receipt, verify_receipt_json,
};

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

const SEED_EXPRESSIONS: &[&str] = &[
    "",
    "0",
    "-1",
    "-9223372036854775808",
    "9223372036854775807",
    "9223372036854775808",
    "1d6",
    "d%",
    "4dF",
    "0d6",
    "1d0",
    "1d20cscf",
    "4d6khsa",
    "2d6rsa",
    "4d6kh3+5",
    "4d6dl1",
    "1d6!>=5",
    "1d6!!>4",
    "1d6!p=6",
    "2d6r<=2ro=3min2max5sa",
    "8d6cs>=5cf<=1sd",
    "(2d6+3)*4/2",
    "1/(1d2-1)",
    "10d2!!>=1!!>=1",
    "(((((1d6)))))",
    "1d6+(2d8-(3d4*2))",
];

fn mutate_expr_bytes(rng: &mut SplitMix64, seed: &str) -> String {
    const ALPHABET: &[u8] = b"0123456789dDfF%+-*/()!p<>=khlmrocsan \t\x7f";
    let mut bytes = seed.as_bytes().to_vec();
    let ops = 1 + rng.gen_range(5);
    for _ in 0..ops {
        match rng.gen_range(4) {
            0 if !bytes.is_empty() => {
                let idx = rng.gen_range(bytes.len());
                bytes[idx] = ALPHABET[rng.gen_range(ALPHABET.len())];
            }
            1 if bytes.len() < MAX_EXPRESSION_BYTES + 16 => {
                let idx = if bytes.is_empty() {
                    0
                } else {
                    rng.gen_range(bytes.len() + 1)
                };
                bytes.insert(idx, ALPHABET[rng.gen_range(ALPHABET.len())]);
            }
            2 if !bytes.is_empty() => {
                let idx = rng.gen_range(bytes.len());
                bytes.remove(idx);
            }
            _ => {
                let tail = ALPHABET[rng.gen_range(ALPHABET.len())];
                bytes.push(tail);
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[test]
fn fuzz_corpus_parse_eval_and_canonical_round_trip() {
    let mut rng = SplitMix64(0x5eed_f022_0001);
    let addr = RollAddress::new(SeedMaterial::Int64(42), 0, "fuzz", "corpus", 0);

    for &seed in SEED_EXPRESSIONS {
        if let Ok(expr) = parse(seed) {
            let canonical = expr.to_canonical_string();
            assert!(canonical.len() <= MAX_CANONICAL_EXPRESSION_BYTES);
            if let Ok((_outcome, receipt)) = evaluate_addressed(&expr, &addr) {
                verify_receipt(&receipt).expect("seed receipt must verify");
                let json = to_canonical_receipt_json(&receipt);
                verify_receipt_json(&json).expect("seed receipt JSON must verify");
            }
        }
    }

    for i in 0..2_500 {
        let seed = SEED_EXPRESSIONS[i % SEED_EXPRESSIONS.len()];
        let mutated = mutate_expr_bytes(&mut rng, seed);
        if let Ok(expr) = parse(&mutated) {
            let canonical = expr.to_canonical_string();
            assert!(canonical.len() <= MAX_CANONICAL_EXPRESSION_BYTES);
            if canonical.len() <= MAX_EXPRESSION_BYTES {
                let reparsed = parse(&canonical).expect("canonical within input cap must reparse");
                assert_eq!(reparsed, expr);
            }
            if let Ok((outcome, receipt)) = evaluate_addressed(&expr, &addr) {
                assert_eq!(outcome.canonical_expression, canonical);
                verify_receipt(&receipt).expect("mutated expression receipt must verify");
                let json = to_canonical_receipt_json(&receipt);
                verify_receipt_json(&json).expect("mutated canonical JSON must verify");
            }
        }
    }
}

#[test]
fn fuzz_corpus_receipt_json_never_panics() {
    let mut rng = SplitMix64(0x5eed_f022_0002);
    let addr = RollAddress::new(SeedMaterial::Int64(99), 1, "fuzz", "receipt", 0);
    let expr = parse("4d6kh3+2").unwrap();
    let (_outcome, receipt) = evaluate_addressed(&expr, &addr).unwrap();
    let valid_json = to_canonical_receipt_json(&receipt);
    verify_receipt_json(&valid_json).expect("baseline receipt must verify");

    let malformed_corpus = [
        "",
        "{}",
        "null",
        "[]",
        "\"string\"",
        "{bad json",
        &valid_json[..valid_json.len() / 2],
        "{\"schema_version\":\"roll.receipt.v1\"}",
    ];
    for input in malformed_corpus {
        assert!(verify_receipt_json(input).is_err());
    }

    let orig = valid_json.as_bytes();
    for _ in 0..500 {
        let mut mutated = orig.to_vec();
        let idx = rng.gen_range(mutated.len());
        let flip = (1 + rng.gen_range(254)) as u8;
        mutated[idx] ^= flip;
        if let Ok(text) = core::str::from_utf8(&mutated)
            && text != valid_json
        {
            let _ = verify_receipt_json(text);
        }
    }
}

#[test]
fn fuzz_corpus_analyze_bounded_and_finite() {
    let corpus = [
        "1d6",
        "4d6kh3",
        "2d6r<=2min2max5",
        "1d6!>=6",
        "1d6!!>5",
        "1d6!p=6",
        "4dF",
        "8d6cs>=5cf<=1",
        "1d20cscf",
        "2d6rsa",
        "4d6khsa",
        "(2d6+3)*2",
    ];

    for input in corpus {
        let expr = parse(input).expect("corpus expression must parse");
        let report = analyze(&expr).expect("corpus expression must analyze");
        let mut mass = 0.0f64;
        for &(val, prob) in report.distribution.entries() {
            assert!(prob.is_finite());
            assert!(prob >= 0.0);
            let _ = val;
            mass += prob;
        }
        assert!(mass > 0.99 && mass <= 1.0001);
        assert!(report.stats.mean.is_finite());
        assert!(report.stats.stddev.is_finite());
        assert!(report.stats.stddev >= 0.0);
        assert!(report.stats.entropy.is_finite());
        assert!(report.stats.entropy >= 0.0);
    }
}
