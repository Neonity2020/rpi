//! Compact unified diff generation and lightweight hashing for `/undo`.

/// Deterministic 64-bit FNV-1a hash used to detect external file edits before `/undo`.
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Stream a file in chunks and compute `(fnv1a_64, byte_len)` without loading it all into memory.
pub fn hash_file(path: &std::path::Path) -> std::io::Result<(u64, u64)> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut total: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        for &byte in &buf[..n] {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        total += n as u64;
    }
    Ok((hash, total))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op<'a> {
    Context(usize, usize, &'a str),
    Delete(usize, &'a str),
    Insert(usize, &'a str),
}

/// Produce a compact unified diff between `before` and `after`, capped at `max_lines`.
///
/// Returns `None` when the contents are identical.
pub fn unified_diff(
    label: &str,
    before: &str,
    after: &str,
    context: usize,
    max_lines: usize,
) -> Option<String> {
    if before == after {
        return None;
    }

    let a: Vec<&str> = before.lines().collect();
    let b: Vec<&str> = after.lines().collect();

    let mut prefix = 0usize;
    while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix + prefix < a.len()
        && suffix + prefix < b.len()
        && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let mut ops: Vec<Op<'_>> = Vec::with_capacity(a.len().max(b.len()) + 4);
    for (idx, line) in a[..prefix].iter().enumerate() {
        ops.push(Op::Context(idx, idx, line));
    }

    let a_mid = &a[prefix..a.len() - suffix];
    let b_mid = &b[prefix..b.len() - suffix];
    emit_middle_ops(a_mid, b_mid, prefix, prefix, &mut ops);

    let a_tail_start = a.len() - suffix;
    let b_tail_start = b.len() - suffix;
    for offset in 0..suffix {
        ops.push(Op::Context(
            a_tail_start + offset,
            b_tail_start + offset,
            a[a_tail_start + offset],
        ));
    }

    let hunks = build_hunks(&ops, context);
    if hunks.is_empty() {
        // Line endings or trailing newline changed without line-text differences.
        return Some(format!(
            "--- a/{label}\n+++ b/{label}\n@@ -1,0 +1,0 @@\n (whitespace/newline change only)"
        ));
    }

    let mut lines = vec![format!("--- a/{label}"), format!("+++ b/{label}")];
    for hunk in hunks {
        lines.extend(hunk);
    }

    let total = lines.len();
    if total > max_lines && max_lines >= 4 {
        let kept = max_lines - 1;
        let omitted = total - kept;
        lines.truncate(kept);
        lines.push(format!("… (+{omitted} more diff lines)"));
    }
    Some(lines.join("\n"))
}

fn emit_middle_ops<'a>(
    a_mid: &[&'a str],
    b_mid: &[&'a str],
    a_base: usize,
    b_base: usize,
    ops: &mut Vec<Op<'a>>,
) {
    let m = a_mid.len();
    let n = b_mid.len();

    if m == 0 {
        for (j, line) in b_mid.iter().enumerate() {
            ops.push(Op::Insert(b_base + j, line));
        }
        return;
    }
    if n == 0 {
        for (i, line) in a_mid.iter().enumerate() {
            ops.push(Op::Delete(a_base + i, line));
        }
        return;
    }

    // Bound DP table size so giant multi-thousand-line writes stay instant.
    if m.saturating_mul(n) > 40_000 {
        for (i, line) in a_mid.iter().enumerate() {
            ops.push(Op::Delete(a_base + i, line));
        }
        for (j, line) in b_mid.iter().enumerate() {
            ops.push(Op::Insert(b_base + j, line));
        }
        return;
    }

    let width = n + 1;
    let mut dp = vec![0u32; (m + 1) * width];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i * width + j] = if a_mid[i] == b_mid[j] {
                1 + dp[(i + 1) * width + (j + 1)]
            } else {
                dp[(i + 1) * width + j].max(dp[i * width + (j + 1)])
            };
        }
    }

    let (mut i, mut j) = (0usize, 0usize);
    while i < m && j < n {
        if a_mid[i] == b_mid[j] {
            ops.push(Op::Context(a_base + i, b_base + j, a_mid[i]));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * width + j] >= dp[i * width + (j + 1)] {
            ops.push(Op::Delete(a_base + i, a_mid[i]));
            i += 1;
        } else {
            ops.push(Op::Insert(b_base + j, b_mid[j]));
            j += 1;
        }
    }
    while i < m {
        ops.push(Op::Delete(a_base + i, a_mid[i]));
        i += 1;
    }
    while j < n {
        ops.push(Op::Insert(b_base + j, b_mid[j]));
        j += 1;
    }
}

fn build_hunks(ops: &[Op<'_>], context: usize) -> Vec<Vec<String>> {
    let change_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| (!matches!(op, Op::Context(..))).then_some(idx))
        .collect();
    if change_indices.is_empty() {
        return Vec::new();
    }

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for idx in change_indices {
        let start = idx.saturating_sub(context);
        let end = (idx + context + 1).min(ops.len());
        match ranges.last_mut() {
            Some((_, prev_end)) if start <= *prev_end => *prev_end = (*prev_end).max(end),
            _ => ranges.push((start, end)),
        }
    }

    let mut hunks = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        let slice = &ops[start..end];
        let a_start = slice
            .iter()
            .find_map(|op| match op {
                Op::Context(ai, _, _) | Op::Delete(ai, _) => Some(*ai + 1),
                Op::Insert(..) => None,
            })
            .unwrap_or(1);
        let b_start = slice
            .iter()
            .find_map(|op| match op {
                Op::Context(_, bi, _) | Op::Insert(bi, _) => Some(*bi + 1),
                Op::Delete(..) => None,
            })
            .unwrap_or(1);

        let a_count = slice
            .iter()
            .filter(|op| matches!(op, Op::Context(..) | Op::Delete(..)))
            .count();
        let b_count = slice
            .iter()
            .filter(|op| matches!(op, Op::Context(..) | Op::Insert(..)))
            .count();

        let mut hunk = Vec::with_capacity(slice.len() + 1);
        hunk.push(format!("@@ -{a_start},{a_count} +{b_start},{b_count} @@"));
        for op in slice {
            match op {
                Op::Context(_, _, line) => hunk.push(format!(" {line}")),
                Op::Delete(_, line) => hunk.push(format!("-{line}")),
                Op::Insert(_, line) => hunk.push(format!("+{line}")),
            }
        }
        hunks.push(hunk);
    }
    hunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_text_produces_no_diff() {
        assert_eq!(unified_diff("a.rs", "x\ny\n", "x\ny\n", 2, 40), None);
    }

    #[test]
    fn single_line_change_renders_hunk_with_context() {
        let before = "line1\nline2\nold\nline4\nline5\n";
        let after = "line1\nline2\nnew\nline4\nline5\n";
        let diff = unified_diff("src/a.rs", before, after, 1, 40).unwrap();
        assert!(diff.contains("--- a/src/a.rs"), "{diff}");
        assert!(diff.contains("+++ b/src/a.rs"), "{diff}");
        assert!(diff.contains("@@ -2,3 +2,3 @@"), "{diff}");
        assert!(diff.contains("-old"), "{diff}");
        assert!(diff.contains("+new"), "{diff}");
    }

    #[test]
    fn new_file_diff_shows_all_added_lines() {
        let diff = unified_diff("new.txt", "", "alpha\nbeta\n", 2, 40).unwrap();
        assert!(diff.contains("+alpha"), "{diff}");
        assert!(diff.contains("+beta"), "{diff}");
    }

    #[test]
    fn huge_diff_is_capped_at_max_lines() {
        let before = (0..50).map(|i| format!("old {i}\n")).collect::<String>();
        let after = (0..50).map(|i| format!("new {i}\n")).collect::<String>();
        let diff = unified_diff("big.txt", &before, &after, 1, 12).unwrap();
        assert_eq!(diff.lines().count(), 12, "{diff}");
        assert!(diff.contains("more diff lines"), "{diff}");
    }

    #[test]
    fn fnv1a_hash_is_stable_and_sensitive() {
        assert_eq!(fnv1a_64(b"hello"), fnv1a_64(b"hello"));
        assert_ne!(fnv1a_64(b"hello"), fnv1a_64(b"hellp"));
    }

    #[test]
    fn hash_file_matches_in_memory_fnv1a() {
        let path = std::env::temp_dir().join(format!("rpi-hash-test-{}.bin", std::process::id()));
        let payload = b"streaming-hash-payload-0123456789".repeat(2500);
        std::fs::write(&path, &payload).unwrap();
        let (hash, len) = hash_file(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(len, payload.len() as u64);
        assert_eq!(hash, fnv1a_64(&payload));
    }
}
