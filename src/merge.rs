//! Pure-Rust content hashing (SHA-256) and 3-way line-by-line Markdown merging
//! with Git-compatible conflict markers (`<<<<<<< RefMD` / `>>>>>>> Outline`).

/// Outcome of a 3-way merge between `base`, `local` (RefMD), and `remote` (Outline).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeOutcome {
    pub text: String,
    pub has_conflicts: bool,
}

/// Normalizes CRLF to LF so cross-platform line endings do not trigger spurious diffs.
pub fn normalize_newlines(input: &str) -> String {
    if input.contains("\r\n") {
        input.replace("\r\n", "\n")
    } else {
        input.to_owned()
    }
}

/// Computes the lowercase hexadecimal FIPS 180-4 SHA-256 digest of normalized text.
pub fn content_hash(text: &str) -> String {
    let normalized = normalize_newlines(text);
    sha256_hex(normalized.as_bytes())
}

/// FIPS 180-4 SHA-256 implementation in safe, dependency-free Rust.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64) * 8;
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for word in h {
        for byte in word.to_be_bytes() {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// Replacement hunk against `base[start..end]`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct EditHunk<'a> {
    start: usize,
    end: usize,
    replacement: Vec<&'a str>,
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split('\n').collect()
    }
}

/// Computes minimal edit hunks transforming `base` into `target` using LCS with
/// common-prefix / common-suffix trimming.
fn diff_hunks<'a>(base: &[&'a str], target: &[&'a str]) -> Option<Vec<EditHunk<'a>>> {
    let mut prefix = 0usize;
    while prefix < base.len() && prefix < target.len() && base[prefix] == target[prefix] {
        prefix += 1;
    }

    let mut base_end = base.len();
    let mut target_end = target.len();
    while base_end > prefix && target_end > prefix && base[base_end - 1] == target[target_end - 1] {
        base_end -= 1;
        target_end -= 1;
    }

    let b_mid = &base[prefix..base_end];
    let t_mid = &target[prefix..target_end];

    if b_mid.is_empty() && t_mid.is_empty() {
        return Some(Vec::new());
    }
    if b_mid.is_empty() {
        return Some(vec![EditHunk {
            start: prefix,
            end: prefix,
            replacement: t_mid.to_vec(),
        }]);
    }
    if t_mid.is_empty() {
        return Some(vec![EditHunk {
            start: prefix,
            end: base_end,
            replacement: Vec::new(),
        }]);
    }

    // Bound DP matrix size to stay well within Wasm 2s CPU / 256MB limits.
    if b_mid.len().saturating_mul(t_mid.len()) > 1_500_000 {
        return None;
    }

    let cols = t_mid.len() + 1;
    let mut dp = vec![0u32; (b_mid.len() + 1) * cols];
    for i in (0..b_mid.len()).rev() {
        for j in (0..t_mid.len()).rev() {
            dp[i * cols + j] = if b_mid[i] == t_mid[j] {
                dp[(i + 1) * cols + (j + 1)] + 1
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
            };
        }
    }

    // Extract matched anchor pairs `(base_idx, target_idx)` in full-array coordinates.
    let mut anchors = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < b_mid.len() && j < t_mid.len() {
        if b_mid[i] == t_mid[j] {
            anchors.push((prefix + i, prefix + j));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            i += 1;
        } else {
            j += 1;
        }
    }
    anchors.push((base_end, target_end));

    let mut hunks = Vec::new();
    let mut prev_b = prefix;
    let mut prev_t = prefix;
    for (anc_b, anc_t) in anchors {
        if anc_b > prev_b || anc_t > prev_t {
            hunks.push(EditHunk {
                start: prev_b,
                end: anc_b,
                replacement: target[prev_t..anc_t].to_vec(),
            });
        }
        prev_b = anc_b + 1;
        prev_t = anc_t + 1;
    }

    Some(hunks)
}

/// Performs a 3-way line-by-line merge of `local` (RefMD) and `remote` (Outline)
/// relative to `base`.
pub fn merge_three_way(base: &str, local: &str, remote: &str) -> MergeOutcome {
    let base_norm = normalize_newlines(base);
    let local_norm = normalize_newlines(local);
    let remote_norm = normalize_newlines(remote);

    if local_norm == remote_norm {
        return MergeOutcome {
            text: local_norm,
            has_conflicts: false,
        };
    }
    if base_norm == local_norm {
        return MergeOutcome {
            text: remote_norm,
            has_conflicts: false,
        };
    }
    if base_norm == remote_norm {
        return MergeOutcome {
            text: local_norm,
            has_conflicts: false,
        };
    }

    let base_lines = split_lines(&base_norm);
    let local_lines = split_lines(&local_norm);
    let remote_lines = split_lines(&remote_norm);

    let (Some(hunks_l), Some(hunks_r)) = (
        diff_hunks(&base_lines, &local_lines),
        diff_hunks(&base_lines, &remote_lines),
    ) else {
        return whole_file_conflict(&local_norm, &remote_norm);
    };

    let mut out_lines: Vec<String> = Vec::new();
    let mut has_conflicts = false;
    let mut base_pos = 0usize;
    let mut idx_l = 0usize;
    let mut idx_r = 0usize;

    while idx_l < hunks_l.len() || idx_r < hunks_r.len() {
        // Pick whichever hunk starts earlier, or check if they overlap.
        let take_left_only = match (hunks_l.get(idx_l), hunks_r.get(idx_r)) {
            (Some(_), None) => Some(true),
            (None, Some(_)) => Some(false),
            (Some(hl), Some(hr)) => {
                if hl.end < hr.start || (hl.end == hr.start && hl.start < hr.start) {
                    Some(true)
                } else if hr.end < hl.start || (hr.end == hl.start && hr.start < hl.start) {
                    Some(false)
                } else {
                    None
                }
            }
            (None, None) => break,
        };

        match take_left_only {
            Some(true) => {
                let hl = &hunks_l[idx_l];
                for line in &base_lines[base_pos..hl.start] {
                    out_lines.push((*line).to_owned());
                }
                for line in &hl.replacement {
                    out_lines.push((*line).to_owned());
                }
                base_pos = hl.end;
                idx_l += 1;
            }
            Some(false) => {
                let hr = &hunks_r[idx_r];
                for line in &base_lines[base_pos..hr.start] {
                    out_lines.push((*line).to_owned());
                }
                for line in &hr.replacement {
                    out_lines.push((*line).to_owned());
                }
                base_pos = hr.end;
                idx_r += 1;
            }
            None => {
                // Overlapping or adjacent edits at the same point: coalesce the full
                // overlapping cluster from both sides.
                let mut cluster_start = hunks_l[idx_l].start.min(hunks_r[idx_r].start);
                let mut cluster_end = hunks_l[idx_l].end.max(hunks_r[idx_r].end);
                let start_l = idx_l;
                let start_r = idx_r;
                idx_l += 1;
                idx_r += 1;

                loop {
                    let mut extended = false;
                    while let Some(hl) = hunks_l.get(idx_l) {
                        if hl.start < cluster_end
                            || (hl.start == cluster_end
                                && hl.start == hl.end
                                && cluster_start == cluster_end)
                        {
                            cluster_start = cluster_start.min(hl.start);
                            cluster_end = cluster_end.max(hl.end);
                            idx_l += 1;
                            extended = true;
                        } else {
                            break;
                        }
                    }
                    while let Some(hr) = hunks_r.get(idx_r) {
                        if hr.start < cluster_end
                            || (hr.start == cluster_end
                                && hr.start == hr.end
                                && cluster_start == cluster_end)
                        {
                            cluster_start = cluster_start.min(hr.start);
                            cluster_end = cluster_end.max(hr.end);
                            idx_r += 1;
                            extended = true;
                        } else {
                            break;
                        }
                    }
                    if !extended {
                        break;
                    }
                }

                for line in &base_lines[base_pos..cluster_start] {
                    out_lines.push((*line).to_owned());
                }

                let left_region = reconstruct_region(
                    &base_lines,
                    cluster_start,
                    cluster_end,
                    &hunks_l[start_l..idx_l],
                );
                let right_region = reconstruct_region(
                    &base_lines,
                    cluster_start,
                    cluster_end,
                    &hunks_r[start_r..idx_r],
                );

                if left_region == right_region {
                    for line in left_region {
                        out_lines.push(line.to_owned());
                    }
                } else {
                    has_conflicts = true;
                    out_lines.push("<<<<<<< RefMD".to_owned());
                    for line in left_region {
                        out_lines.push(line.to_owned());
                    }
                    out_lines.push("=======".to_owned());
                    for line in right_region {
                        out_lines.push(line.to_owned());
                    }
                    out_lines.push(">>>>>>> Outline".to_owned());
                }

                base_pos = cluster_end;
            }
        }
    }

    for line in &base_lines[base_pos..] {
        out_lines.push((*line).to_owned());
    }

    MergeOutcome {
        text: out_lines.join("\n"),
        has_conflicts,
    }
}

fn reconstruct_region<'a>(
    base: &[&'a str],
    region_start: usize,
    region_end: usize,
    hunks: &[EditHunk<'a>],
) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut pos = region_start;
    for hunk in hunks {
        if hunk.start > pos {
            out.extend_from_slice(&base[pos..hunk.start]);
        }
        out.extend_from_slice(&hunk.replacement);
        pos = hunk.end;
    }
    if region_end > pos {
        out.extend_from_slice(&base[pos..region_end]);
    }
    out
}

fn whole_file_conflict(local: &str, remote: &str) -> MergeOutcome {
    MergeOutcome {
        text: format!(
            "<<<<<<< RefMD\n{}\n=======\n{}\n>>>>>>> Outline",
            local, remote
        ),
        has_conflicts: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn merges_disjoint_edits_cleanly() {
        let base = "# Title\n\nSection A\nOriginal A\n\nSection B\nOriginal B\n";
        let local = "# Title\n\nSection A\nEdited in RefMD\n\nSection B\nOriginal B\n";
        let remote = "# Title\n\nSection A\nOriginal A\n\nSection B\nEdited in Outline\n";

        let merged = merge_three_way(base, local, remote);
        assert!(!merged.has_conflicts);
        assert_eq!(
            merged.text,
            "# Title\n\nSection A\nEdited in RefMD\n\nSection B\nEdited in Outline\n"
        );
    }

    #[test]
    fn identical_concurrent_edits_converge_without_conflict() {
        let base = "line 1\nline 2\nline 3";
        let local = "line 1\nsame change\nline 3";
        let remote = "line 1\r\nsame change\r\nline 3";

        let merged = merge_three_way(base, local, remote);
        assert!(!merged.has_conflicts);
        assert_eq!(merged.text, "line 1\nsame change\nline 3");
    }

    #[test]
    fn overlapping_edits_produce_conflict_markers() {
        let base = "intro\nshared line\noutro";
        let local = "intro\nrefmd version\noutro";
        let remote = "intro\noutline version\noutro";

        let merged = merge_three_way(base, local, remote);
        assert!(merged.has_conflicts);
        assert_eq!(
            merged.text,
            "intro\n<<<<<<< RefMD\nrefmd version\n=======\noutline version\n>>>>>>> Outline\noutro"
        );
    }
}
