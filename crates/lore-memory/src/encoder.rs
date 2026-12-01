//! Network-free Potion 2M inference using the tokenizer and weights linked into the binary.
use std::sync::OnceLock;

use sha2::{Digest, Sha256};
use tokenizers::{Tokenizer, TruncationParams};

use crate::vectors::Embedding;

/// Includes the tokenizer implementation and the pooling/truncation contract used by the vector cache.
pub const MODEL_REVISION: &str =
    "potion-base-2M@389b9f64be5aa4ae7a6bc6fe95ef20ce485ae5da/tokenizers-0.23.2/mean-l2-512-v1";
const WEIGHTS: &[u8] = include_bytes!("../assets/potion-2m/model.safetensors");
const TOKENIZER: &[u8] = include_bytes!("../assets/potion-2m/tokenizer.json");
const CONFIG: &[u8] = include_bytes!("../assets/potion-2m/config.json");
const CHECKSUMS: &str = include_str!("../assets/potion-2m/SHA256SUMS");
const ROWS: usize = 29_528;
const WIDTH: usize = 64;
const ROW_BYTES: usize = WIDTH * size_of::<f32>();

pub struct Potion {
    tokenizer: Tokenizer,
    matrix: &'static [u8],
    unknown: u32,
}

fn verified(bytes: &[u8], filename: &str) -> bool {
    let digest = format!("{:x}", Sha256::digest(bytes));
    CHECKSUMS
        .lines()
        .any(|line| line.split_once("  ") == Some((digest.as_str(), filename)))
}

impl Potion {
    /// Invalid bundled data disables dense recall. No filesystem or network lookup occurs.
    #[must_use]
    pub fn bundled() -> Option<&'static Self> {
        static MODEL: OnceLock<Option<Potion>> = OnceLock::new();
        MODEL
            .get_or_init(|| Self::load(WEIGHTS, TOKENIZER, CONFIG))
            .as_ref()
    }

    fn load(weights: &'static [u8], tokenizer: &[u8], config: &[u8]) -> Option<Self> {
        if !verified(config, "config.json")
            || !verified(tokenizer, "tokenizer.json")
            || !verified(weights, "model.safetensors")
        {
            return None;
        }
        // This pinned safetensors file has one F32 tensor immediately after its JSON header.
        let (length, payload) = weights.split_first_chunk::<8>()?;
        let header = usize::try_from(u64::from_le_bytes(*length)).ok()?;
        let matrix = payload.get(header..)?;
        if matrix.len() != ROWS * ROW_BYTES {
            return None;
        }
        let mut tokenizer = Tokenizer::from_bytes(tokenizer).ok()?;
        tokenizer
            .with_truncation(Some(TruncationParams {
                max_length: 512,
                ..Default::default()
            }))
            .ok()?;
        let unknown = tokenizer.token_to_id("[UNK]")?;
        Some(Self {
            tokenizer,
            matrix,
            unknown,
        })
    }

    /// Mean-pool known WordPiece tokens and L2-normalize. Zero means no dense evidence.
    #[must_use]
    pub fn encode(&self, text: &str) -> Embedding {
        let Ok(tokens) = self.tokenizer.encode_fast(text, false) else {
            return [0.; WIDTH];
        };
        let mut vector = [0.; WIDTH];
        let mut count = 0u16;
        for &id in tokens.get_ids() {
            if id == self.unknown {
                continue;
            }
            let offset = id as usize * ROW_BYTES;
            let Some(row) = self.matrix.get(offset..offset + ROW_BYTES) else {
                return [0.; WIDTH];
            };
            for (sum, bytes) in vector.iter_mut().zip(row.as_chunks::<4>().0) {
                *sum += f32::from_le_bytes(*bytes);
            }
            count += 1;
        }
        if count > 0 {
            for x in &mut vector {
                *x /= f32::from(count);
            }
            let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
            if norm > 0. {
                for x in &mut vector {
                    *x /= norm;
                }
            }
        }
        vector
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    // All 64 components came from upstream model2vec 0.11.0, not this implementation.
    fn matches_reference(text: &str, expected: &str) {
        let actual = Potion::bundled().unwrap().encode(text);
        let reference = expected
            .split_whitespace()
            .map(|s| s.parse::<f32>().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(reference.len(), WIDTH);
        for (i, (result, target)) in actual.into_iter().zip(reference).enumerate() {
            assert!(
                (result - target).abs() < 1e-6,
                "coordinate {i}: {result} vs {target}"
            );
        }
    }

    #[test]
    fn matches_upstream_wordpiece_and_pooling() {
        matches_reference("Use sentence case in release headings.",
            "-0.315032452 0.172415048 -0.131384 -0.255164385 0.110178381 0.0827968419 0.11843171 -0.00283144671
             -0.15112254 -0.00852094498 -0.0480472371 -0.112053357 0.0804892406 -0.00350031769 0.0579002537 -0.0788899511
             0.0488269329 -0.00844987202 0.00294884806 -0.0199446548 0.061015781 -0.0422849581 -0.060851112 0.0327251144
             -0.00661768718 -0.0265360288 -0.122867033 -0.0192629099 -0.0918891802 0.0613422208 -0.249590844 -0.0922308713
             0.0839433521 -0.116880961 -0.000880015898 0.192374587 0.134325847 -0.128433049 -0.154894188 -0.105034381
             -0.166493759 -0.176946089 0.058986634 -0.167887852 -0.178057089 0.100810245 -0.177428648 -0.0356555805
             0.0989092886 0.128240392 0.119961567 0.0951927081 -0.0174754187 0.0729564726 -0.0124962833 -0.170278296
             -0.190247744 -0.118019678 0.222481027 0.000267006457 0.307987034 -0.0300478041 0.0217671897 -0.128483251");
        matches_reference("CAFÉ, coöperate—東京! 🤖",
            "-0.00410334161 0.1735349 -0.0947391912 -0.0562567934 -0.0524541587 0.188214168 0.0341135077 -0.0252787247
             0.174122736 0.0375718325 0.163740277 -0.200769171 0.0437441841 0.0951567292 0.154195204 -0.118755586
             0.330819428 -0.000344161119 0.0194005407 0.155103475 -0.155509561 -0.0920979306 -0.122060694 -0.0658944845
             0.0963814631 -0.178056836 -0.0635293424 -0.0170107931 -0.173816368 0.0424958244 -0.167154431 -0.137960672
             -0.08418037 0.0999692976 0.00554466434 0.0379377604 -0.0172658972 0.245800942 -0.110869266 0.0435615629
             0.186533406 0.0527855344 -0.230944946 -0.110970497 0.136177748 0.0419010036 0.134731472 -0.00499893073
             -0.111075036 -0.0724265203 -0.145314381 0.0375247076 0.177674547 -0.00617263792 -0.0181453284 0.182990581
             -0.0690605268 0.0834892914 -0.098021619 -0.00615286781 -0.108925454 0.0895650759 -0.264783025 0.0887966231");
    }

    #[test]
    fn ignores_unknowns_after_truncation_and_preserves_empty_inputs() {
        let model = Potion::bundled().unwrap();
        for text in ["", "  \r\n", "🤖", "[UNK]", &"a".repeat(101)] {
            assert_eq!(model.encode(text), [0.; WIDTH]);
        }
        assert_eq!(model.encode("🧊 atlas"), model.encode("atlas"));
        let known = "atlas ".repeat(512);
        assert_eq!(model.encode(&format!("{known}stone")), model.encode(&known));
        assert_eq!(
            model.encode(&format!("{}atlas", "🤖 ".repeat(512))),
            [0.; WIDTH]
        );
    }

    #[test]
    fn missing_and_changed_assets_fail_closed() {
        assert!(Potion::load(&[], TOKENIZER, CONFIG).is_none());
        assert!(Potion::load(WEIGHTS, b"{}", CONFIG).is_none());
        assert!(Potion::load(WEIGHTS, TOKENIZER, b"{}").is_none());
        let mut changed = WEIGHTS.to_vec();
        let last = changed.last_mut().unwrap();
        *last ^= 1;
        assert!(!verified(&changed, "model.safetensors"));
    }
}
