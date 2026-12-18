use std::collections::HashMap;

use crate::query::Query;
use crate::table::{NUM_COLUMNS, Table};

const UNIQUE_FLAGS: usize = 4;
const BLOCK_LENGTHS: usize = UNIQUE_FLAGS + NUM_COLUMNS;
const NUM_BLOCKS: usize = NUM_COLUMNS + NUM_COLUMNS * NUM_COLUMNS;
const HEADER_LEN: usize = BLOCK_LENGTHS + 2 * NUM_BLOCKS;

pub fn build_statistics(table: &Table, statistics: &mut [u8]) {
    let n = table.num_rows() as u32;
    let debug = std::env::var_os("MARKS_DEBUG").is_some();

    statistics[..4].copy_from_slice(&n.to_le_bytes());

    let mut arrays: Vec<Vec<u32>> = Vec::with_capacity(NUM_BLOCKS);
    let mut unique = Vec::with_capacity(NUM_COLUMNS);
    for column in table.columns.iter() {
        let mut sorted: Vec<u32> = column.to_vec();
        sorted.sort_unstable();
        unique.push(sorted.windows(2).all(|pair| pair[0] != pair[1]));
        arrays.push(sorted);
    }

    for f in 0..NUM_COLUMNS {
        for g in 0..NUM_COLUMNS {
            if unique[g] {
                arrays.push(Vec::new());
            } else {
                arrays.push(group_maxima(table.columns[f], table.columns[g]));
            }
        }
    }

    let mut ratio = 1.02;
    let mut all_marks: Vec<Vec<(u32, (u32, u32))>>;
    let mut blocks: Vec<Vec<u8>>;
    loop {
        all_marks = arrays
            .iter()
            .map(|array| build_marks(array, ratio))
            .collect();
        blocks = all_marks
            .iter()
            .zip(arrays.iter())
            .map(|(marks, array)| encode_marks(marks, array.len() as u32))
            .collect();
        let total: usize = blocks.iter().map(|block| block.len()).sum();
        if total <= statistics.len() - HEADER_LEN {
            break;
        }
        ratio = 1.0 + (ratio - 1.0) * 1.1;
    }

    if debug {
        for index in 0..NUM_COLUMNS {
            eprintln!("column {index}: #marks = {}", all_marks[index].len());
            check_marks(&arrays[index], &all_marks[index]);
        }
    }

    for index in 0..NUM_COLUMNS {
        statistics[UNIQUE_FLAGS + index] = unique[index] as u8;
    }

    let mut offset = HEADER_LEN;
    for (index, block) in blocks.iter().enumerate() {
        let length_at = BLOCK_LENGTHS + 2 * index;
        statistics[length_at..length_at + 2].copy_from_slice(&(block.len() as u16).to_le_bytes());
        statistics[offset..offset + block.len()].copy_from_slice(block);
        offset += block.len();
    }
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

fn encode_marks(marks: &[(u32, (u32, u32))], n: u32) -> Vec<u8> {
    let mut out = Vec::new();
    write_varint(&mut out, n);
    write_varint(&mut out, marks.len() as u32);
    let (mut prev_value, mut prev_count) = (0, n);
    for &(_, (value, count)) in marks {
        write_varint(&mut out, value - prev_value);
        write_varint(&mut out, prev_count - count);
        (prev_value, prev_count) = (value, count);
    }
    out
}

fn decode_marks(block: &[u8]) -> Vec<(u32, (u32, u32))> {
    let mut pos = 0;
    let n = read_varint(block, &mut pos);
    let len = read_varint(block, &mut pos);
    let mut marks = Vec::with_capacity(len as usize);
    let (mut value, mut count) = (0, n);
    for _ in 0..len {
        value += read_varint(block, &mut pos);
        count -= read_varint(block, &mut pos);
        marks.push((n, (value, count)));
    }
    marks
}

fn check_marks(sorted: &[u32], marks: &[(u32, (u32, u32))]) {
    let per_row: Vec<u32> = sorted.to_vec();
    let mut per_distinct = per_row.clone();
    per_distinct.dedup();

    let (violations, score) = measure(sorted, marks, &per_row);
    eprintln!("  per row:      violations = {violations}, score = {score:.2}");
    let (violations, score) = measure(sorted, marks, &per_distinct);
    eprintln!("  per distinct: violations = {violations}, score = {score:.2}");
}

fn measure(sorted: &[u32], marks: &[(u32, (u32, u32))], xs: &[u32]) -> (usize, f64) {
    let mut violations = 0;
    let mut score_sum = 0.0;

    for &x in xs {
        let t = count_greater(sorted, x) as u32;
        let (l, u) = bounds_from_marks(marks, x);
        if l > t || t > u {
            violations += 1;
            continue;
        }
        let (t, width) = (t as f64, (u - l) as f64);
        score_sum += 1.0 + (t + 1.0) / (t + 1.0 + width);
    }

    (violations, 50.0 * score_sum / xs.len() as f64)
}

pub fn estimate(statistics: &[u8], query: &Query) -> (u64, u64) {
    let f = query.filter_column;
    let g = query.group_column;
    let block_index = if statistics[UNIQUE_FLAGS + g] == 1 {
        f
    } else {
        NUM_COLUMNS + f * NUM_COLUMNS + g
    };

    let mut offset = HEADER_LEN;
    let mut block = &statistics[0..0];
    for index in 0..=block_index {
        let length_at = BLOCK_LENGTHS + 2 * index;
        let length = u16::from_le_bytes(statistics[length_at..length_at + 2].try_into().unwrap());
        block = &statistics[offset..offset + length as usize];
        offset += length as usize;
    }

    let marks = decode_marks(block);
    let (l, u) = bounds_from_marks(&marks, query.filter_constant);

    if query.having_constant == 0 {
        (l as u64, u as u64)
    } else {
        (0, u as u64)
    }
}

fn count_greater(sorted: &[u32], x: u32) -> usize {
    let idx = sorted.partition_point(|&v| v <= x);
    sorted.len() - idx
}

fn mark_counts(n: usize, ratio: f64) -> Vec<usize> {
    let mut marks = Vec::new();
    let mut k = 1;
    while k <= n {
        marks.push(k);
        let next = (k as f64 * ratio).ceil() as usize;
        k = next.max(k + 1);
    }
    marks
}

fn build_marks(sorted: &[u32], ratio: f64) -> Vec<(u32, (u32, u32))> {
    let n = sorted.len();
    let n32 = n as u32;
    let mut marks = Vec::new();

    for k in mark_counts(n, ratio).into_iter().rev() {
        if k >= n {
            continue;
        }

        let value = sorted[n - k - 1];
        let count = count_greater(sorted, value) as u32;

        if marks.last() != Some(&(n32, (value, count))) {
            marks.push((n32, (value, count)));
        }
    }

    if let Some(&max_value) = sorted.last() {
        if marks.last().map(|&(_, (value, _))| value) != Some(max_value) {
            marks.push((n32, (max_value, 0)));
        }
    }

    if let Some(&min_value) = sorted.first() {
        let count = count_greater(sorted, min_value) as u32;
        if marks.first().map(|&(_, (value, _))| value) != Some(min_value) {
            marks.insert(0, (n32, (min_value, count)));
        }
    }

    marks
}

fn bounds_from_marks(marks: &[(u32, (u32, u32))], x: u32) -> (u32, u32) {
    if marks.is_empty() {
        return (0, 0);
    }

    let n = marks[0].0;
    let idx = marks.partition_point(|&(_, (value, _))| value <= x);

    if idx == 0 {
        return (n, n);
    }

    if marks[idx - 1].1.0 == x {
        return (marks[idx - 1].1.1, marks[idx - 1].1.1);
    }

    if idx == marks.len() {
        return (0, marks[idx - 1].1.1);
    }

    (marks[idx].1.1 + 1, marks[idx - 1].1.1)
}

fn group_maxima(filter: &[u32], group: &[u32]) -> Vec<u32> {
    let mut map: HashMap<u32, u32> = HashMap::new();
    for (&x, &y) in filter.iter().zip(group.iter()) {
        match map.get_mut(&y) {
            Some(max) => {
                if x > *max {
                    *max = x;
                }
            }
            None => {
                map.insert(y, x);
            }
        }
    }
    let mut result: Vec<u32> = map.into_values().collect();
    result.sort_unstable();
    result
}
