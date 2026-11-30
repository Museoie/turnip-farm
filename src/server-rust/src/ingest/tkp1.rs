//! TKP1 pose-blob codec and canonical 10 Hz resampling (POSE_FORMAT.md).
//! Decoding lives in `tkp1_codec.rs`, which the web client shares, and is
//! re-exported here. Ported from `src/ingest/tkp1.ts`.
//!
//! The Bun original streams (`canonicalizeStaged` over a `ReadableStream`)
//! because a staged upload is never held whole; these Rust functions take
//! whole byte slices instead — the caller (`R2BlobStore::get` + the worker)
//! already caps the staged download at 64 MiB. The batch form still holds
//! the gunzipped plain bytes, the decoded and resampled frames, and the
//! encoded canonical bytes in memory, so `canonicalize_staged` bounds the
//! resampled frame count from the declared header before allocating those
//! vectors: a highly-compressible staged blob that would resample past the
//! cap is rejected instead of expanding in memory. `canonicalize_staged`
//! is the batch equivalent of `canonicalizeStaged`.

pub use crate::ingest::tkp1_codec::*;

use crate::r2::MAX_CANONICAL_BLOB_BYTES;
use flate2::read::MultiGzDecoder;
use flate2::{Compress, Compression, FlushCompress};
use std::io::Read;

// The canonical blob is deflated in blocks of this size, each on its own, so
// its bytes depend on the blob alone: every read of an upload yields the same
// bytes, whatever the staged stream's chunking or timing.
pub const GZIP_BLOCK_BYTES: usize = 64 * 1024;

/// The most canonical frames a blob can hold: the canonical plain bytes
/// (24-byte header + 204 bytes per frame) for this many frames fit in
/// `MAX_CANONICAL_BLOB_BYTES`. Resampling a 1 Hz source to 10 Hz yields
/// ~10x its frame count, so this — not the staged size — is what bounds
/// the resampled allocation: a staged blob gunzipping to just under the
/// cap at 1 Hz would otherwise need several times the cap in frames.
pub const MAX_CANONICAL_FRAMES: usize =
    (MAX_CANONICAL_BLOB_BYTES as usize - TKP1_HEADER_BYTES) / TKP1_FRAME_BYTES;

/// How many canonical frames `frame_count` source frames at `rate_hz`
/// resample to, without allocating any frame. Rejects rates outside
/// 1..=30 Hz, like `CanonicalResampler::new`.
pub fn resampled_frame_count(rate_hz: f32, frame_count: usize) -> Result<usize, Tkp1Error> {
    Ok(CanonicalResampler::new(rate_hz, frame_count)?.out_count)
}

// RFC 1952 member header: deflate, no flags, mtime 0, OS unknown.
const GZIP_HEADER: [u8; 10] = [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];

/// CRC-32 (IEEE, the gzip checksum). Implemented here rather than pulling
/// in `crc32fast`: the table is generated once at compile time.
const fn crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC32_TABLE: [u32; 256] = crc32_table();

pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = CRC32_TABLE[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

/// Resamples to the canonical 10 Hz grid (POSE_FORMAT.md §6) one source
/// frame at a time, holding only the previous frame. The output header
/// carries sample_rate_hz = 10 and preserves the as-sent rate in
/// source_sample_rate_hz. Gaps break interpolation: a canonical frame
/// touching a gap frame on either side is itself a gap.
pub struct CanonicalResampler {
    rate_hz: f32,
    /// How many canonical frames the whole source yields.
    pub out_count: usize,
    emitted: usize,
    pushed: usize,
    previous: Option<Vec<u8>>,
}

impl CanonicalResampler {
    pub fn new(rate_hz: f32, frame_count: usize) -> Result<Self, Tkp1Error> {
        if !(MIN_SOURCE_HZ..=MAX_SOURCE_HZ).contains(&rate_hz) {
            return Err(Tkp1Error::new(format!(
                "source_sample_rate_hz {rate_hz} outside {MIN_SOURCE_HZ}..{MAX_SOURCE_HZ}"
            )));
        }
        // Exactly 10 Hz: the grid coincides with the source frames, so this is
        // a byte-identical passthrough (no float rounding through interpolation).
        let out_count = if rate_hz == CANONICAL_HZ {
            frame_count
        } else {
            (((frame_count as f64 - 1.0) / rate_hz as f64) * CANONICAL_HZ as f64).floor() as usize
                + 1
        };
        Ok(Self {
            rate_hz,
            out_count,
            emitted: 0,
            pushed: 0,
            previous: None,
        })
    }

    /// The canonical frames that `frame`, the next source frame in order,
    /// completes.
    pub fn push(&mut self, frame: &[u8]) -> Vec<Vec<u8>> {
        let j = self.pushed;
        self.pushed += 1;
        let mut out = Vec::new();
        while self.emitted < self.out_count {
            let p = self.position(self.emitted);
            if p > j as f64 {
                break;
            }
            // Every earlier position was emitted with an earlier frame, so
            // j - 1 < p <= j: p lands on this frame or between it and the last.
            let frac = p - p.floor();
            if frac == 0.0 {
                out.push(frame.to_vec());
            } else if is_gap_frame(self.previous.as_ref().unwrap()) || is_gap_frame(frame) {
                out.push(vec![0u8; TKP1_FRAME_BYTES]);
            } else {
                out.push(interpolate_frame(
                    self.previous.as_ref().unwrap(),
                    frame,
                    frac,
                ));
            }
            self.emitted += 1;
        }
        self.previous = Some(frame.to_vec());
        out
    }

    /// Throws unless every canonical frame was emitted.
    pub fn finish(&self) -> Result<(), Tkp1Error> {
        if self.emitted != self.out_count {
            return Err(Tkp1Error::new(format!(
                "resampled {} of {} canonical frames",
                self.emitted, self.out_count
            )));
        }
        Ok(())
    }

    // p = t * r with t = k/10; computed as (k*r)/10 so integer rates hit
    // exact integers, then snapped to kill float dust near integers.
    fn position(&self, k: usize) -> f64 {
        if self.rate_hz == CANONICAL_HZ {
            return k as f64;
        }
        let p = (k as f64 * self.rate_hz as f64) / CANONICAL_HZ as f64;
        let nearest = p.round();
        if (p - nearest).abs() <= 1e-9 * (1.0f64).max(p.abs()) {
            nearest
        } else {
            p
        }
    }
}

pub fn resample_to_canonical_10hz(decoded: &DecodedTkp1) -> Result<DecodedTkp1, Tkp1Error> {
    let mut resampler =
        CanonicalResampler::new(decoded.source_sample_rate_hz, decoded.frame_count)?;
    // Bound the output before allocating it: the resampled frames, the
    // encoded blob and the canonical gzip are each bounded by the frame
    // count, so this caps the whole resample at roughly the canonical cap
    // instead of ~10x it at 1 Hz.
    if resampler.out_count > MAX_CANONICAL_FRAMES {
        return Err(Tkp1Error::new(format!(
            "resampled frame count {} exceeds {MAX_CANONICAL_FRAMES}",
            resampler.out_count
        )));
    }
    let mut frames = Vec::with_capacity(resampler.out_count);
    for frame in &decoded.frames {
        frames.extend(resampler.push(frame));
    }
    resampler.finish()?;
    Ok(DecodedTkp1 {
        frame_count: resampler.out_count,
        source_sample_rate_hz: decoded.source_sample_rate_hz,
        frames,
    })
}

const CANONICAL_NAN_BITS: u32 = 0x7fc00000;

fn interpolate_frame(a: &[u8], b: &[u8], frac: f64) -> Vec<u8> {
    let mut out = vec![0u8; TKP1_FRAME_BYTES];
    for c in 0..TKP1_KEYPOINT_COUNT as usize * 3 {
        let va = f32::from_le_bytes(a[c * 4..c * 4 + 4].try_into().unwrap());
        let vb = f32::from_le_bytes(b[c * 4..c * 4 + 4].try_into().unwrap());
        let v = (1.0 - frac) * va as f64 + frac * vb as f64;
        // setFloat32 may write any NaN encoding, and two reads of one upload got
        // different ones; one fixed NaN keeps the canonical bytes reproducible.
        let bits = if v.is_nan() {
            CANONICAL_NAN_BITS
        } else {
            (v as f32).to_bits()
        };
        out[c * 4..c * 4 + 4].copy_from_slice(&bits.to_le_bytes());
    }
    out
}

/// The canonical gzip framing (PINNED, conformance/README.md): one gzip
/// member, mtime 0, the payload deflated in 64 KiB blocks, each block
/// compressed by a FRESH deflate stream and sync-flushed (`Z_SYNC_FLUSH`),
/// then a final empty finished block, CRC-32 and size trailer.
///
/// The fresh-compressor-per-block choice is load-bearing for byte
/// identity: Bun's `deflateRawSync` creates a new zlib context per call.
/// Verified byte-for-byte against the Bun canonicalizer (see
/// `canonical_gzip_matches_the_bun_output_*`): this only matches with the
/// `zlib-ng` flate2 backend at the default level 6 — miniz_oxide and
/// stock zlib produce different bytes. The conformance suite itself only
/// requires the framing properties + decoded-content equality, so a
/// future zlib-ng version drift would fail the byte-exact unit tests here
/// first, not the suite.
pub fn canonical_gzip(tkp1_bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(tkp1_bytes.len() / 2 + 64);
    out.extend_from_slice(&GZIP_HEADER);
    let mut off = 0;
    while off < tkp1_bytes.len() {
        let n = (tkp1_bytes.len() - off).min(GZIP_BLOCK_BYTES);
        let block = &tkp1_bytes[off..off + n];
        out.extend_from_slice(&deflate_sync_flush(block));
        off += n;
    }
    out.extend_from_slice(&deflate_finish_empty());
    out.extend_from_slice(&crc32_ieee(tkp1_bytes).to_le_bytes());
    out.extend_from_slice(&(tkp1_bytes.len() as u32).to_le_bytes());
    out
}

/// One fresh raw-deflate stream over `block`, sync-flushed
/// (`Z_SYNC_FLUSH`): the output ends at a byte boundary with the
/// `00 00 FF FF` marker, so the next block's bytes continue the same
/// deflate stream.
fn deflate_sync_flush(block: &[u8]) -> Vec<u8> {
    deflate_with(block, FlushCompress::Sync)
}

/// A fresh raw-deflate stream over no input, finished (`Z_FINISH`): the
/// final empty block that ends the deflate stream.
fn deflate_finish_empty() -> Vec<u8> {
    deflate_with(&[], FlushCompress::Finish)
}

fn deflate_with(input: &[u8], flush: FlushCompress) -> Vec<u8> {
    let mut comp = Compress::new(Compression::default(), false);
    let mut buf = Vec::with_capacity(input.len() * 2 + 1024);
    let _ = comp.compress_vec(input, &mut buf, flush);
    let produced = comp.total_out() as usize;
    buf.truncate(produced);
    buf
}

/// Gunzip `gzipped` under a hard output cap (a zip bomb fails at the cap,
/// not after expanding). Non-gzip input fails as
/// `Tkp1Error("staged object is not valid gzip")`.
pub fn gunzip_capped(gzipped: &[u8], max_bytes: u64) -> Result<Vec<u8>, Tkp1Error> {
    let mut decoder = MultiGzDecoder::new(gzipped);
    let mut out = Vec::new();
    let mut chunk = [0u8; 65536];
    loop {
        match decoder.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&chunk[..n]);
                if out.len() as u64 > max_bytes {
                    return Err(Tkp1Error::new(format!(
                        "staged decompressed size exceeds {max_bytes} bytes"
                    )));
                }
            }
            Err(_) => {
                return Err(Tkp1Error::new("staged object is not valid gzip"));
            }
        }
    }
    Ok(out)
}

/// The canonical `.tkp1.gz` for a staged upload: gunzip under a hard
/// output cap, decode fail-closed, resample to 10 Hz, encode, gzip
/// (mtime = 0). Batch equivalent of `canonicalizeStaged` in `tkp1.ts`.
pub fn canonicalize_staged(staged_gzipped: &[u8], max_bytes: u64) -> Result<Vec<u8>, Tkp1Error> {
    let plain = gunzip_capped(staged_gzipped, max_bytes)?;
    // Bound the decoded and resampled frame counts from the declared
    // header BEFORE `decode_tkp1` allocates the frame vectors: the
    // gunzip cap bounds the staged plain bytes, but at 1 Hz the resampled
    // output is ~10x the input, so only the resampled count bounds the
    // allocations below. A blob whose canonical plain bytes would exceed
    // `max_bytes` is rejected here, while the encoded bytes are still
    // unallocated. Short inputs fall through to `decode_tkp1`, which
    // reports them the same way it always did.
    if plain.len() >= TKP1_HEADER_BYTES {
        let (frame_count, rate_hz) = decode_tkp1_header(&plain)?;
        let out_count = resampled_frame_count(rate_hz, frame_count)?;
        let canonical_plain_bytes =
            TKP1_HEADER_BYTES as u64 + TKP1_FRAME_BYTES as u64 * out_count as u64;
        if canonical_plain_bytes > max_bytes {
            return Err(Tkp1Error::new(format!(
                "resampled blob size {canonical_plain_bytes} exceeds {max_bytes} bytes"
            )));
        }
    }
    let decoded = decode_tkp1(&plain)?;
    canonicalize_decoded(&decoded)
}

/// Resample + encode + canonical-gzip for an already-decoded blob.
pub fn canonicalize_decoded(decoded: &DecodedTkp1) -> Result<Vec<u8>, Tkp1Error> {
    Ok(canonical_gzip(&encode_tkp1(&resample_to_canonical_10hz(
        decoded,
    )?)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::tkp1_codec::{make_blob, section_11_1};
    use flate2::read::GzDecoder;

    fn channel(frame: &[u8], kp: usize, ch: usize) -> f32 {
        f32::from_le_bytes(
            frame[kp * 12 + ch * 4..kp * 12 + ch * 4 + 4]
                .try_into()
                .unwrap(),
        )
    }

    fn gunzip(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        GzDecoder::new(bytes).read_to_end(&mut out).unwrap();
        out
    }

    fn gzip_plain(bytes: &[u8]) -> Vec<u8> {
        use flate2::write::GzEncoder;
        use std::io::Write;
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(bytes).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn section_11_3_five_frames_at_24hz_yields_2_canonical_frames() {
        // The spec's worked values: S[2].nose.x = 0.50, S[3].nose.x = 0.55.
        let xs = [0.4f32, 0.45, 0.5, 0.55, 0.6];
        let blob = make_blob(5, 24.0, |i, k| {
            if k == 0 {
                (xs[i], 0.2, 0.9)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let out = resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap();
        assert_eq!(out.frame_count, 2);
        // Canonical frame 0 at t=0 → exactly source frame 0.
        assert!((channel(&out.frames[0], 0, 0) - 0.4).abs() < 1e-6);
        // Canonical frame 1 at t=0.1 → p=2.4 → 0.6*S[2] + 0.4*S[3] = 0.52.
        assert!((channel(&out.frames[1], 0, 0) - 0.52).abs() < 1e-5);
    }

    #[test]
    fn section_11_3_gap_variant_s3_a_gap_makes_canonical_frame_1_a_gap() {
        let blob = make_blob(5, 24.0, |i, k| {
            if i == 3 || k != 0 {
                (0.0, 0.0, 0.0)
            } else {
                (0.5 + i as f32 * 0.05, 0.2, 0.9)
            }
        });
        let out = resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap();
        assert_eq!(out.frame_count, 2);
        assert!(is_gap_frame(&out.frames[1]));
        // Not 0.6 * S[2]: no pose is synthesized across missing data.
        assert_eq!(channel(&out.frames[1], 0, 0), 0.0);
    }

    #[test]
    fn gap_on_the_left_side_also_breaks_interpolation() {
        let blob = make_blob(5, 24.0, |i, k| {
            if i == 2 || k != 0 {
                (0.0, 0.0, 0.0)
            } else {
                (0.5 + i as f32 * 0.05, 0.2, 0.9)
            }
        });
        let out = resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap();
        assert!(is_gap_frame(&out.frames[1]));
    }

    #[test]
    fn hz_30_to_10_downsample_frame_count() {
        let blob = make_blob(31, 30.0, |i, k| {
            if k == 0 {
                (i as f32, 0.5, 0.9)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let out = resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap();
        assert_eq!(out.frame_count, 11);
        // Grid points land exactly on source frames (p = 3k).
        assert_eq!(channel(&out.frames[0], 0, 0), 0.0);
        assert_eq!(channel(&out.frames[10], 0, 0), 30.0);
    }

    #[test]
    fn hz_25_to_10_fractional_interpolation() {
        let blob = make_blob(6, 25.0, |i, k| {
            if k == 0 {
                (i as f32 * 0.1, 0.5, 0.9)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let out = resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap();
        assert_eq!(out.frame_count, 3); // floor(5/25*10)+1
                                        // k=1: t=0.1 → p=2.5 → 0.5*S[2] + 0.5*S[3] = 0.25.
        assert!((channel(&out.frames[1], 0, 0) - 0.25).abs() < 1e-5);
        // k=2: t=0.2 → p=5 → exactly S[5].
        assert!((channel(&out.frames[2], 0, 0) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn below_10_hz_upsampled() {
        let blob = make_blob(3, 5.0, |i, k| {
            if k == 0 {
                (i as f32, 0.5, 0.9)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let out = resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap();
        assert_eq!(out.frame_count, 5); // floor(2/5*10)+1
        assert_eq!(channel(&out.frames[0], 0, 0), 0.0);
        assert_eq!(channel(&out.frames[4], 0, 0), 2.0);
        assert!((channel(&out.frames[1], 0, 0) - 0.5).abs() < 1e-5);
    }

    #[test]
    fn exactly_10_hz_is_a_byte_identical_passthrough() {
        let blob = make_blob(4, 10.0, |i, k| (i as f32 * 0.1 + k as f32 * 0.01, 0.5, 0.9));
        let out = encode_tkp1(&resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap());
        assert_eq!(out, blob);
    }

    #[test]
    fn single_frame_yields_a_single_canonical_frame() {
        let blob = make_blob(1, 30.0, |_, k| {
            if k == 0 {
                (0.7, 0.3, 0.95)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let out = resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap();
        assert_eq!(out.frame_count, 1);
        assert!((channel(&out.frames[0], 0, 0) - 0.7).abs() < 1e-6);
    }

    #[test]
    fn rejects_source_rates_outside_1_to_30_hz() {
        for r in [0.5f32, 31.0] {
            let blob = make_blob(4, r, |i, k| {
                if k == 0 {
                    (i as f32 * 0.1, 0.5, 0.9)
                } else {
                    (0.0, 0.0, 0.0)
                }
            });
            assert!(
                resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).is_err(),
                "rate {r} was accepted"
            );
        }
    }

    #[test]
    fn output_header_carries_canonical_rate_and_preserves_the_as_sent_rate() {
        let blob = make_blob(6, 25.0, |i, k| {
            if k == 0 {
                (i as f32 * 0.1, 0.5, 0.9)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let out = encode_tkp1(&resample_to_canonical_10hz(&decode_tkp1(&blob).unwrap()).unwrap());
        assert_eq!(f32::from_le_bytes(out[12..16].try_into().unwrap()), 10.0);
        assert_eq!(f32::from_le_bytes(out[16..20].try_into().unwrap()), 25.0);
        assert_eq!(u32::from_le_bytes(out[8..12].try_into().unwrap()), 3);
    }

    #[test]
    fn an_interpolated_nan_is_written_as_one_fixed_nan() {
        let blob = make_blob(5, 24.0, |i, k| {
            if k == 0 {
                (if i == 2 { f32::NAN } else { 0.5 }, 0.2, 0.9)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let mut blob = blob;
        // A NaN with a nonstandard payload in frame 2's nose x.
        blob[24 + 2 * 204..24 + 2 * 204 + 4].copy_from_slice(&0x7fa00001u32.to_le_bytes());
        let out = gunzip(
            &canonicalize_staged(&gzip_plain(&blob), crate::r2::MAX_CANONICAL_BLOB_BYTES).unwrap(),
        );
        // Canonical frame 1 sits at p = 2.4, between source frames 2 and 3.
        assert_eq!(
            u32::from_le_bytes(out[24 + 204..24 + 204 + 4].try_into().unwrap()),
            0x7fc00000
        );
    }

    // Canonical-gzip fixtures, produced once by the Bun canonicalizer
    // (src/ingest/tkp1.ts `canonicalizeStaged`) over fixed inputs:
    // - small: POSE_FORMAT.md §11.1, 3 frames @10 Hz (636 plain bytes).
    // - big10: 1000 frames @10 Hz, sin/cos motion (204024 plain bytes —
    //   4 deflate blocks, so the blocked framing is exercised).
    // - big30: 1000 frames @30 Hz, same motion (resampled to 334 frames).
    // The staged inputs are plain `gzipSync` of the same plain bytes.
    #[test]
    fn canonical_gzip_matches_the_bun_output_small() {
        let plain = include_bytes!("../../tests/fixtures/plain-small.bin");
        let want = include_bytes!("../../tests/fixtures/canon-small.bin");
        assert_eq!(canonical_gzip(plain).as_slice(), want.as_slice());
    }

    #[test]
    fn canonical_gzip_matches_the_bun_output_big_10hz() {
        let plain = include_bytes!("../../tests/fixtures/plain-big10.bin");
        let want = include_bytes!("../../tests/fixtures/canon-big10.bin");
        assert_eq!(canonical_gzip(plain).as_slice(), want.as_slice());
    }

    #[test]
    fn canonical_gzip_matches_the_bun_output_big_30hz_resampled() {
        let plain = include_bytes!("../../tests/fixtures/plain-big30.bin");
        let want = include_bytes!("../../tests/fixtures/canon-big30.bin");
        assert_eq!(canonical_gzip(plain).as_slice(), want.as_slice());
    }

    #[test]
    fn canonical_gzip_framing_properties() {
        // A single gzip member, mtime 0, that standard decoders read with
        // its CRC and size checked — the properties the conformance suite
        // pins (ingest.test.ts), independent of byte identity.
        let blob = make_blob(1000, 10.0, |i, k| {
            (
                ((i as f64 / 7.0 + k as f64).sin() * 0.5) as f32,
                ((i as f64 / 5.0 + k as f64).cos() * 0.5) as f32,
                if i % 13 == 0 { 0.0 } else { 0.9 },
            )
        });
        let out = canonical_gzip(&blob);
        assert_eq!(&out[..10], &[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff]);
        assert_eq!(gunzip(&out), blob);
        // Corrupt a CRC byte: standard decoders must reject it.
        let mut corrupt = out.clone();
        let n = corrupt.len();
        corrupt[n - 5] ^= 1;
        assert!(GzDecoder::new(&corrupt[..])
            .read_to_end(&mut Vec::new())
            .is_err());
    }

    #[test]
    fn canonicalize_staged_matches_the_bun_output_for_each_fixture() {
        let cases: [(&[u8], &[u8]); 3] = [
            (
                include_bytes!("../../tests/fixtures/staged-small.gz"),
                include_bytes!("../../tests/fixtures/canon-small.bin"),
            ),
            (
                include_bytes!("../../tests/fixtures/staged-big10.gz"),
                include_bytes!("../../tests/fixtures/canon-big10.bin"),
            ),
            (
                include_bytes!("../../tests/fixtures/staged-big30.gz"),
                include_bytes!("../../tests/fixtures/canon-big30.bin"),
            ),
        ];
        for (staged, want) in cases {
            let got = canonicalize_staged(staged, crate::r2::MAX_CANONICAL_BLOB_BYTES).unwrap();
            assert_eq!(got.as_slice(), want, "staged fixture mismatch");
            // Decoded content is identical even where the staged bytes differ.
            assert_eq!(gunzip(&got), gunzip(want));
        }
    }

    #[test]
    fn canonicalize_staged_rejects_non_gzip() {
        let err =
            canonicalize_staged(b"not gzip", crate::r2::MAX_CANONICAL_BLOB_BYTES).unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid TKP1 blob: staged object is not valid gzip"
        );
    }

    #[test]
    fn canonicalize_staged_rejects_output_over_max_bytes_without_expanding_it() {
        // 1,000 zero bytes gzip to ~30 bytes: a zip bomb in miniature. With a
        // 10-byte cap the transform must fail once the expansion passes the cap.
        let bomb = gzip_plain(&vec![0u8; 1000]);
        let err = canonicalize_staged(&bomb, 10).unwrap_err();
        assert!(err.to_string().contains("exceeds 10 bytes"), "{err}");
    }

    #[test]
    fn canonicalize_staged_accepts_a_blob_that_decompresses_to_exactly_max_bytes() {
        let blob = section_11_1();
        let out = canonicalize_staged(&gzip_plain(&blob), blob.len() as u64).unwrap();
        assert_eq!(gunzip(&out), blob);
    }

    #[test]
    fn canonicalize_staged_rejects_a_1hz_blob_that_would_resample_past_the_cap() {
        // 20 frames at 1 Hz: 4,104 plain bytes, but 191 canonical frames
        // (38,988 plain bytes). With a 5,000-byte cap the gunzip passes
        // and the decode would fit, so only the pre-allocation resampled
        // bound can reject it — and it must do so without allocating the
        // 191 resampled frames.
        let blob = make_blob(20, 1.0, |i, k| {
            if k == 0 {
                (i as f32, 0.5, 0.9)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let err = canonicalize_staged(&gzip_plain(&blob), 5_000).unwrap_err();
        assert!(err.to_string().contains("exceeds 5000 bytes"), "{err}");
    }

    #[test]
    fn canonicalize_staged_accepts_a_1hz_blob_at_the_resampled_bound() {
        // 2 frames at 1 Hz resample to 11 canonical frames: 2,268 plain
        // bytes. Exactly at the cap it passes; one byte under, it fails.
        let blob = make_blob(2, 1.0, |i, k| {
            if k == 0 {
                (i as f32, 0.5, 0.9)
            } else {
                (0.0, 0.0, 0.0)
            }
        });
        let out = canonicalize_staged(&gzip_plain(&blob), 2_268).unwrap();
        assert_eq!(gunzip(&out).len(), 2_268);
        let err = canonicalize_staged(&gzip_plain(&blob), 2_267).unwrap_err();
        assert!(err.to_string().contains("exceeds 2267 bytes"), "{err}");
    }

    #[test]
    fn resample_rejects_a_frame_count_past_the_canonical_cap() {
        // The check runs before any frame is touched: the decoded blob
        // carries no frames at all here, only a frame count past the cap
        // at 1 Hz.
        let decoded = DecodedTkp1 {
            frame_count: MAX_CANONICAL_FRAMES + 1,
            source_sample_rate_hz: 1.0,
            frames: Vec::new(),
        };
        let err = resample_to_canonical_10hz(&decoded).unwrap_err();
        assert!(
            err.to_string().contains("resampled frame count"),
            "{err}"
        );
    }

    #[test]
    fn canonicalize_staged_fail_closed_on_mutations() {
        for (name, blob) in [
            ("bad magic", {
                let mut b = section_11_1();
                b[0] = 0x58;
                b
            }),
            ("truncated", {
                let mut b = section_11_1();
                b.truncate(b.len() - 10);
                b
            }),
            ("trailing byte", {
                let mut b = section_11_1();
                b.push(0);
                b
            }),
            ("empty", Vec::new()),
        ] {
            assert!(
                canonicalize_staged(&gzip_plain(&blob), crate::r2::MAX_CANONICAL_BLOB_BYTES)
                    .is_err(),
                "mutation {name} was accepted"
            );
        }
    }

    #[test]
    fn crc32_matches_the_known_vector() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF43926);
        assert_eq!(crc32_ieee(b""), 0);
    }
}
