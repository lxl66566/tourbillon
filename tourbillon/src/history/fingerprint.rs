//! Normalized self-hash of the running executable, plus the derived keys
//! (DESIGN sections 6.1-6.2).

use std::{hash::Hasher, io, path::Path};

use xxhash_rust::xxh3::{Xxh3, xxh3_128};

use super::{BenchKey, ConfigHash, EnvHash, Fingerprint, mask::mask_volatile};
use crate::types::MeasureConfig;

/// Hash the executable at `exe` with volatile fields masked. Parse failures
/// of known object formats fall back to a raw hash of the file bytes, so
/// this never fails to produce a fingerprint (false-miss-only discipline).
///
/// The file is read fully into memory (cargo binaries run 3-30 MB) and the
/// volatile ranges are zeroed on that in-memory copy; the file on disk is
/// never modified. The short-lived duplicate costs at most one extra
/// file-sized allocation.
pub fn hash_executable(exe: &Path) -> io::Result<Fingerprint> {
    let mut bytes = std::fs::read(exe)?;
    mask_volatile(&mut bytes);
    Ok(Fingerprint(xxh3_128(&bytes)))
}

/// xxh3-128 of the canonical bench id; its hex form is the results filename
/// (DESIGN section 6.2), so user strings never touch the filesystem.
#[must_use]
pub fn bench_key(id: &str) -> BenchKey {
    BenchKey(xxh3_128(id.as_bytes()))
}

/// xxh3-128 over the measurement-affecting knobs (DESIGN section 6.2).
/// Floats are hashed as bit patterns, not values, so the hash is exact:
/// `0.02` hashes identically across platforms and `NaN` payloads cannot
/// alias real configurations. Analysis-only knobs are excluded. The
/// timer choice is hashed as its wire name: it changes what the numbers
/// mean (wall time versus CPU time), so switching it re-measures instead
/// of mixing records under one key.
#[must_use]
pub fn config_hash(cfg: &MeasureConfig) -> ConfigHash {
    let mut h = Xxh3::new();
    h.write(&cfg.slice_ns.to_le_bytes());
    h.write(&cfg.max_time_ns.to_le_bytes());
    h.write(&cfg.precision.to_bits().to_le_bytes());
    h.write(&cfg.confidence.to_bits().to_le_bytes());
    h.write(&cfg.noise_threshold.to_bits().to_le_bytes());
    h.write(&cfg.min_samples.to_le_bytes());
    h.write(cfg.timer.name().as_bytes());
    ConfigHash(h.digest128())
}

/// xxh3-128 over the user-tracked environment (`--track-env`), hashed
/// separately from `config_hash`: only runs that opt in carry one, so
/// a suite adopting env identity re-measures its own stored results
/// exactly once, and untracked suites stay cached. Keys hash in sorted
/// order; a key's absence hashes differently from an empty value.
#[must_use]
pub fn env_hash(tracked: &std::collections::BTreeMap<String, Option<String>>) -> EnvHash {
    let mut h = Xxh3::new();
    for (key, value) in tracked {
        h.write(key.as_bytes());
        h.write(&[0]);
        match value {
            Some(value) => {
                h.write(&[1]);
                h.write(value.as_bytes());
            },
            None => h.write(&[0]),
        }
    }
    EnvHash(h.digest128())
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::{super::mask::pe_fixture, *};
    use crate::types::Timer;
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Temp file removed on drop; tests write fixture binaries through it.
    struct TempFile(PathBuf);

    impl TempFile {
        fn create(bytes: &[u8]) -> io::Result<Self> {
            let path = std::env::temp_dir().join(format!(
                "tourbillon-fp-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed),
            ));
            std::fs::write(&path, bytes)?;
            Ok(TempFile(path))
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn pe_volatile_only_changes_keep_the_fingerprint() -> Result<(), io::Error> {
        let a = TempFile::create(&pe_fixture(0x1111_1111, 0x2222_2222, [0xab; 16], 0x90))?;
        let b = TempFile::create(&pe_fixture(
            0x9999_9999, // different COFF TimeDateStamp
            0x7777_7777, // different debug TimeDateStamp
            [0xcd; 16],  // different RSDS GUID
            0x90,        // identical code
        ))?;
        assert_eq!(hash_executable(&a.0)?, hash_executable(&b.0)?);
        Ok(())
    }

    #[test]
    fn pe_code_change_changes_the_fingerprint() -> Result<(), io::Error> {
        let a = TempFile::create(&pe_fixture(1, 2, [0xab; 16], 0x90))?;
        let b = TempFile::create(&pe_fixture(1, 2, [0xab; 16], 0x91))?;
        assert_ne!(hash_executable(&a.0)?, hash_executable(&b.0)?);
        Ok(())
    }

    #[test]
    fn fingerprint_is_stable_across_calls() -> Result<(), io::Error> {
        let a = TempFile::create(&pe_fixture(1, 2, [0xab; 16], 0x90))?;
        assert_eq!(hash_executable(&a.0)?, hash_executable(&a.0)?);
        Ok(())
    }

    #[test]
    fn xxh3_128_reference_vectors() {
        // Canonical XXH3-128 digests (default seed) from the xxHash C
        // reference, pinning the algorithm output independently of the
        // implementing crate. `to_hex` renders high64||low64.
        assert_eq!(bench_key("").to_hex(), "99aa06d3014798d86001c324468d497f");
        assert_eq!(
            bench_key("abc").to_hex(),
            "06b05ab6733a618578af5f94892f3950"
        );
    }

    #[test]
    fn bench_key_is_stable_and_distinct() {
        // The hex form is the persisted on-disk filename, so the digest of
        // a fixed id is pinned byte-for-byte.
        assert_eq!(
            bench_key("sort/quick/n=1000").to_hex(),
            "9133c287aca51949ed1c65981ddbba50"
        );
        assert_ne!(
            bench_key("sort/quick/n=1000"),
            bench_key("sort/insert/n=1000")
        );
        // The hex form is the on-disk filename.
        assert_eq!(bench_key("x").to_hex().len(), 32);
    }

    #[test]
    fn env_hash_is_stable_order_independent_and_value_sensitive() {
        let map =
            |pairs: &[(&str, Option<&str>)]| -> std::collections::BTreeMap<String, Option<String>> {
                pairs
                    .iter()
                    .map(|(key, value)| ((*key).to_owned(), value.map(str::to_owned)))
                    .collect()
            };
        let base = map(&[("ZSTD_SHAPE_NS", Some("4096")), ("ZSTD_SEEDS", Some("7"))]);
        // Insertion order cannot show through: the map is keyed-sorted.
        let same = map(&[("ZSTD_SEEDS", Some("7")), ("ZSTD_SHAPE_NS", Some("4096"))]);
        assert_eq!(env_hash(&base), env_hash(&same));
        // A changed value and a missing key both change the identity.
        let changed = map(&[("ZSTD_SHAPE_NS", Some("8192")), ("ZSTD_SEEDS", Some("7"))]);
        assert_ne!(env_hash(&base), env_hash(&changed));
        let missing = map(&[("ZSTD_SHAPE_NS", Some("4096"))]);
        assert_ne!(env_hash(&base), env_hash(&missing));
        // An absent key hashes differently from an empty value, and no
        // tracked keys at all is the caller's `None`, never a hash.
        let unset = map(&[("ZSTD_SHAPE_NS", None)]);
        let empty = map(&[("ZSTD_SHAPE_NS", Some(""))]);
        assert_ne!(env_hash(&unset), env_hash(&empty));
        assert_eq!(env_hash(&base).to_hex().len(), 32);
    }

    #[test]
    fn config_hash_is_exact_and_knob_sensitive() {
        let base = MeasureConfig {
            slice_ns: 5_000_000,
            max_time_ns: 10_000_000_000,
            precision: 0.02,
            confidence: 0.95,
            noise_threshold: 0.01,
            min_samples: 0,
            timer: Timer::Wall,
            timer_resolution_ns: 25,
        };
        assert_eq!(config_hash(&base), config_hash(&base));
        let looser = MeasureConfig {
            precision: 0.05,
            ..base
        };
        assert_ne!(config_hash(&base), config_hash(&looser));
        let longer = MeasureConfig {
            slice_ns: 6_000_000,
            ..base
        };
        assert_ne!(config_hash(&base), config_hash(&longer));
        let noisier = MeasureConfig {
            noise_threshold: 0.02,
            min_samples: 0,
            ..base
        };
        assert_ne!(config_hash(&base), config_hash(&noisier));
        let surer = MeasureConfig {
            confidence: 0.99,
            ..base
        };
        assert_ne!(config_hash(&base), config_hash(&surer));
        let capped = MeasureConfig {
            max_time_ns: 5_000_000_000,
            ..base
        };
        assert_ne!(config_hash(&base), config_hash(&capped));
        // The measured clock granularity is machine state, not a knob:
        // re-measuring the clock (a min-delta that jitters by a
        // nanosecond between runs) must not invalidate cached results.
        let resampled = MeasureConfig {
            timer_resolution_ns: 26,
            ..base
        };
        assert_eq!(config_hash(&base), config_hash(&resampled));
        // The CLI sample floor is measurement-affecting like precision.
        let floored = MeasureConfig {
            min_samples: 8,
            ..base
        };
        assert_ne!(config_hash(&base), config_hash(&floored));
        // The timer choice changes what the numbers mean (wall time
        // versus CPU time), so it is its own dimension in the key:
        // switching it re-measures instead of resuming the other
        // clock's records.
        let cpu_timed = MeasureConfig {
            timer: Timer::Cpu,
            ..base
        };
        assert_ne!(config_hash(&base), config_hash(&cpu_timed));
        // The hex form is persisted in results files, so the digest of a
        // fixed config is pinned byte-for-byte.
        assert_eq!(
            config_hash(&base).to_hex(),
            "f902ec4e907350d53012ff575e819521"
        );
    }
}
