//! All your code, including helper functions, needs to go into this file

use crate::query::Query;
use crate::table::{NUM_COLUMNS, Table};

// Layout of the statistics (all integers little endian):
//   [0, 4)                      number of rows n (u32)
//   [4, 4 + 5)                  per column: 1 if all values are distinct, else 0
//   [9, 9 + 10)                 per column: length of its block in bytes (u16)
//   [HEADER_LEN, ...)           the blocks of column 0, 1, ..., 4 one after another
// A block holds the marks of one column as varints: the number of marks, then for every
// mark (value - previous value) and (previous count - count). The first mark's
// "previous value" is 0 and its "previous count" is n.
const UNIQUE_FLAGS: usize = 4;
const BLOCK_LENGTHS: usize = UNIQUE_FLAGS + NUM_COLUMNS;
const HEADER_LEN: usize = BLOCK_LENGTHS + 2 * NUM_COLUMNS;

/// From a table (five columns) construct statistics inside the zero-initialized region of 16 kB
pub fn build_statistics(table: &Table, statistics: &mut [u8]) {
    let n = table.num_rows() as u32;
    let block_budget = (statistics.len() - HEADER_LEN) / NUM_COLUMNS;
    let debug = std::env::var_os("MARKS_DEBUG").is_some();

    statistics[..4].copy_from_slice(&n.to_le_bytes());

    let mut offset = HEADER_LEN;
    for (index, column) in table.columns.iter().enumerate() {
        let mut sorted: Vec<u32> = column.to_vec();
        sorted.sort_unstable();
        let is_unique = sorted.windows(2).all(|pair| pair[0] != pair[1]);

        let mut marks = build_marks(&sorted);
        if debug {
            eprintln!("column {index}: #marks = {}", marks.len());
            check_marks(&sorted, &marks);
        }

        // Any subset of the marks still gives correct bounds (only wider), so when the
        // block does not fit, drop every second mark.
        let mut block = encode_marks(&marks, n);
        while block.len() > block_budget && marks.len() > 2 {
            marks = thin_marks(marks);
            block = encode_marks(&marks, n);
        }

        statistics[UNIQUE_FLAGS + index] = is_unique as u8;
        let length_at = BLOCK_LENGTHS + 2 * index;
        statistics[length_at..length_at + 2].copy_from_slice(&(block.len() as u16).to_le_bytes());
        statistics[offset..offset + block.len()].copy_from_slice(&block);
        offset += block.len();
    }
}

/// Keeps every second mark, and always the last one (the max, count 0).
fn thin_marks(marks: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    let last = marks.len() - 1;
    marks
        .into_iter()
        .enumerate()
        .filter(|&(i, _)| i % 2 == 0 || i == last)
        .map(|(_, mark)| mark)
        .collect()
}

fn write_varint(out: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        out.push((value & 0x7f) as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn read_varint(bytes: &[u8], pos: &mut usize) -> u32 {
    let mut value = 0;
    let mut shift = 0;
    loop {
        let byte = bytes[*pos];
        *pos += 1;
        value |= ((byte & 0x7f) as u32) << shift;
        if byte < 0x80 {
            return value;
        }
        shift += 7;
    }
}

fn encode_marks(marks: &[(u32, u32)], n: u32) -> Vec<u8> {
    let mut out = Vec::new();
    write_varint(&mut out, marks.len() as u32);
    let (mut prev_value, mut prev_count) = (0, n);
    for &(value, count) in marks {
        write_varint(&mut out, value - prev_value);
        write_varint(&mut out, prev_count - count);
        (prev_value, prev_count) = (value, count);
    }
    out
}

fn decode_marks(block: &[u8], n: u32) -> Vec<(u32, u32)> {
    let mut pos = 0;
    let len = read_varint(block, &mut pos);
    let mut marks = Vec::with_capacity(len as usize);
    let (mut value, mut count) = (0, n);
    for _ in 0..len {
        value += read_varint(block, &mut pos);
        count -= read_varint(block, &mut pos);
        marks.push((value, count));
    }
    marks
}

/// Debug check: for every x in the column, the bounds must contain the true count.
/// Measured twice: x over every row (frequent values weigh more) and over distinct values.
fn check_marks(sorted: &[u32], marks: &[(u32, u32)]) {
    let per_row: Vec<u32> = sorted.to_vec();
    let mut per_distinct = per_row.clone();
    per_distinct.dedup();

    let (violations, score) = measure(sorted, marks, &per_row);
    eprintln!("  per row:      violations = {violations}, score = {score:.2}");
    let (violations, score) = measure(sorted, marks, &per_distinct);
    eprintln!("  per distinct: violations = {violations}, score = {score:.2}");
}

/// Returns (number of misses, workload score) of the bounds over the given x values.
fn measure(sorted: &[u32], marks: &[(u32, u32)], xs: &[u32]) -> (usize, f64) {
    let n = sorted.len() as u32;
    let mut violations = 0;
    let mut score_sum = 0.0;

    for &x in xs {
        let t = count_greater(sorted, x) as u32;
        let (l, u) = bounds_from_marks(marks, n, x);
        if l > t || t > u {
            violations += 1;
            continue;
        }
        let (t, width) = (t as f64, (u - l) as f64);
        score_sum += 1.0 + (t + 1.0) / (t + 1.0 + width);
    }

    (violations, 50.0 * score_sum / xs.len() as f64)
}

/// Interpret your statistics to provide a (lower, upper) cardinality estimate
pub fn estimate(statistics: &[u8], query: &Query) -> (u64, u64) {
    let n = u32::from_le_bytes(statistics[..4].try_into().unwrap());

    let mut offset = HEADER_LEN;
    let mut block = &statistics[0..0];
    for index in 0..=query.filter_column {
        let length_at = BLOCK_LENGTHS + 2 * index;
        let length = u16::from_le_bytes(statistics[length_at..length_at + 2].try_into().unwrap());
        block = &statistics[offset..offset + length as usize];
        offset += length as usize;
    }

    let marks = decode_marks(block, n);
    let (rows_low, rows_high) = bounds_from_marks(&marks, n, query.filter_constant);

    // Filter workload: the group column has one group per row, so groups = rows.
    if statistics[UNIQUE_FLAGS + query.group_column] == 1 && query.having_constant == 0 {
        return (rows_low as u64, rows_high as u64);
    }

    // Otherwise only the proven rows bound is known: at most one group per row, and at
    // least one group if some row survives (sums are positive, so y = 0 keeps every group).
    let low = if query.having_constant == 0 {
        rows_low.min(1)
    } else {
        0
    };
    (low as u64, rows_high as u64)
}

fn count_greater(sorted: &[u32], x: u32) -> usize {
    let idx = sorted.partition_point(|&v| v <= x);
    sorted.len() - idx
}

/// Ratio between two consecutive marks once k is large (2% => interval width ~2% of t).
const MARK_RATIO: f64 = 1.02;

/// Answers k (number of groups) for which we store a mark: 1, 2, 3, ... then ~2% apart, up to n.
/// `marks[n]`holds Vec<(count of marks, value of column)>
fn mark_counts(n: usize) -> Vec<usize> {
    let mut marks = Vec::new();
    let mut k = 1;
    while k <= n {
        marks.push(k);
        // ceil + max(k + 1) guarantees strictly increasing even when k * ratio < k + 1.
        let next = (k as f64 * MARK_RATIO).ceil() as usize;
        k = next.max(k + 1);
    }
    marks
}

fn build_marks(sorted: &[u32]) -> Vec<(u32, u32)> {
    let n = sorted.len();
    let mut marks = Vec::new();

    for k in mark_counts(n).into_iter().rev() {
        if k >= n {
            continue;
        }

        let value = sorted[n - k - 1];
        let count = count_greater(sorted, value) as u32;

        if marks.last() != Some(&(value, count)) {
            marks.push((value, count));
        }
    }

    // The real max of the column: nothing is greater than it. Only add it when the
    // last mark is not already the max (duplicates would break the sorted order).
    if let Some(&max_value) = sorted.last() {
        if marks.last().map(|&(value, _)| value) != Some(max_value) {
            marks.push((max_value, 0));
        }
    }

    // The real min of the column: below it every row survives, so the first mark must
    // be the min to answer exactly for x < min. Skip it when the first mark already is.
    if let Some(&min_value) = sorted.first() {
        let count = count_greater(sorted, min_value) as u32;
        if marks.first().map(|&(value, _)| value) != Some(min_value) {
            marks.insert(0, (min_value, count));
        }
    }

    marks
}

fn bounds_from_marks(marks: &[(u32, u32)], n: u32, x: u32) -> (u32, u32) {
    if marks.is_empty() {
        return (0, n);
    }

    let idx = marks.partition_point(|&(value, _)| value <= x);

    // The first mark is the min of the column, so x below it is below every row.
    if idx == 0 {
        return (n, n);
    }

    if idx > 0 && marks[idx - 1].0 == x {
        return (marks[idx - 1].1, marks[idx - 1].1);
    }

    if idx == marks.len() {
        return (0, marks[idx - 1].1);
    }

    // marks[idx].0 > x and that value is present in the column, so at least one row
    // equal to it is also greater than x: the lower bound gains 1.
    (marks[idx].1 + 1, marks[idx - 1].1)
}
