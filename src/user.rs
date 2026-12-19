use std::collections::HashMap;

use crate::query::Query;
use crate::table::{NUM_COLUMNS, Table};

// Header: rows (u32), unique flags, num_lines, num_levels (both 0 = no HAVING data), then one
// u16 length per block. The blocks follow in the order of their lengths: the filter/group mark
// blocks, then the HAVING line, group-size and line-code blocks.
const UNIQUE_FLAGS: usize = 4;
const NUM_LINES_AT: usize = UNIQUE_FLAGS + NUM_COLUMNS;
const NUM_LEVELS_AT: usize = NUM_LINES_AT + 1;
const BLOCK_LENGTHS: usize = NUM_LEVELS_AT + 1;
const NUM_BLOCKS: usize = NUM_COLUMNS + NUM_COLUMNS * NUM_COLUMNS;
const NUM_HAVING_BLOCKS: usize =
    NUM_COLUMNS + NUM_COLUMNS * NUM_COLUMNS + NUM_COLUMNS * NUM_COLUMNS * NUM_COLUMNS;
const HEADER_LEN: usize = BLOCK_LENGTHS + 2 * (NUM_BLOCKS + NUM_HAVING_BLOCKS);

/// Grid sizes (lines, levels) of the HAVING data, finest first.
const SHAPES: [(usize, usize); 7] = [(8, 12), (6, 12), (6, 10), (6, 8), (5, 8), (4, 8), (3, 4)];

/// Builds the 16 kB statistics for all five columns and their filter/group pairs.
/// Encodes mark blocks for the sorted columns and group-maxima arrays, shrinking the ratio until they fit.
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

    let groups: Vec<Groups> = table
        .columns
        .iter()
        .zip(&arrays)
        .map(|(column, sorted)| number_groups(column, sorted))
        .collect();
    let mut maxima: Vec<Vec<u32>> = Vec::with_capacity(NUM_COLUMNS * NUM_COLUMNS);
    for filter in table.columns.iter() {
        for group in &groups {
            maxima.push(group_maxima(filter, group));
        }
    }
    for (index, pair_maxima) in maxima.iter().enumerate() {
        // Every group of a unique column is one row, so its filter block already has the answer.
        if unique[index % NUM_COLUMNS] {
            arrays.push(Vec::new());
        } else {
            arrays.push(pair_maxima.clone());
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
        // Two configurations, so a hard-coded 8 or 12 somewhere shows up as a mismatch.
        check_split_encoding(table, NUM_LINES, NUM_LEVELS);
        check_split_encoding(table, 6, 10);
        eprintln!("split encoding: round trip ok");
    }

    for index in 0..NUM_COLUMNS {
        statistics[UNIQUE_FLAGS + index] = unique[index] as u8;
    }

    // Filter and group come first; HAVING gets the finest grid that fits into what is left.
    let used: usize = blocks.iter().map(|block| block.len()).sum();
    let remaining = statistics.len() - HEADER_LEN - used;
    let chosen = SHAPES.iter().find_map(|&(num_lines, num_levels)| {
        let lines: Vec<Vec<Option<u32>>> = arrays[..NUM_COLUMNS]
            .iter()
            .map(|sorted| line_positions(sorted, num_lines))
            .collect();
        // Counting the codes is cheap, so skip a grid that cannot fit before computing its SUMs.
        if count_codes(&lines, &maxima, num_levels) > remaining {
            return None;
        }
        let having = encode_having_blocks(table, &groups, &maxima, &lines, num_levels);
        let bytes: usize = having.iter().map(|block| block.len()).sum();
        (bytes <= remaining).then_some((num_lines, num_levels, having, bytes))
    });
    if let Some((num_lines, num_levels, having, bytes)) = chosen {
        statistics[NUM_LINES_AT] = num_lines as u8;
        statistics[NUM_LEVELS_AT] = num_levels as u8;
        blocks.extend(having);
        if debug {
            eprintln!("having grid {num_lines} x {num_levels}: {bytes} of {remaining} bytes");
            // The misses and the score are those of the grid that is actually stored.
            check_having(table, num_lines, num_levels);
        }
    } else if debug {
        eprintln!("having grid: none fits into {remaining} bytes");
    }

    // Without HAVING data its block lengths stay 0 (the buffer starts zeroed).
    let mut offset = HEADER_LEN;
    for (index, block) in blocks.iter().enumerate() {
        let length_at = BLOCK_LENGTHS + 2 * index;
        statistics[length_at..length_at + 2].copy_from_slice(&(block.len() as u16).to_le_bytes());
        statistics[offset..offset + block.len()].copy_from_slice(block);
        offset += block.len();
    }
}

/// The number of level codes (one byte each) of one grid size, a lower bound of its total bytes.
fn count_codes(lines: &[Vec<Option<u32>>], maxima: &[Vec<u32>], num_levels: usize) -> usize {
    let mut codes = 0;
    for (index, pair_maxima) in maxima.iter().enumerate() {
        for size in groups_per_line(pair_maxima, &lines[index / NUM_COLUMNS]) {
            codes += NUM_COLUMNS * level_positions(size, num_levels).len();
        }
    }
    codes
}

/// All HAVING blocks of one grid size: a line block per filter column, a group-size block per
/// (filter, group), then a code block per (filter, group, sum).
fn encode_having_blocks(
    table: &Table,
    groups: &[Groups],
    maxima: &[Vec<u32>],
    lines: &[Vec<Option<u32>>],
    num_levels: usize,
) -> Vec<Vec<u8>> {
    let mut blocks: Vec<Vec<u8>> = lines.iter().map(|lines| encode_lines(lines)).collect();
    for (index, pair_maxima) in maxima.iter().enumerate() {
        blocks.push(encode_group_sizes(pair_maxima, &lines[index / NUM_COLUMNS]));
    }
    for (filter, lines) in table.columns.iter().zip(lines) {
        let rows = rows_by_line(filter, lines);
        for group in groups {
            for sum in table.columns.iter() {
                blocks.push(encode_line_codes(&line_sums(&rows, group, sum), num_levels));
            }
        }
    }
    blocks
}

/// Appends a u32 to the buffer as a base-128 varint to save bytes.
/// Small deltas between consecutive marks then fit in a single byte.
fn write_varint(out: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        out.push((value & 0x7f) as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Writes a u64 as a base-128 varint for HAVING block metadata.
/// The format matches `read_varint_u64` and uses only the bytes the value needs.
fn write_varint_u64(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Reads one base-128 u64 varint and advances the current position.
/// Mirrors `write_varint_u64` for SUM minima and maxima.
fn read_varint_u64(bytes: &[u8], pos: &mut usize) -> u64 {
    let mut value = 0u64;
    let mut shift = 0;
    loop {
        let byte = bytes[*pos];
        *pos += 1;
        value |= ((byte & 0x7f) as u64) << shift;
        if byte < 0x80 {
            return value;
        }
        shift += 7;
    }
}

/// Reads one base-128 varint from the buffer at pos and advances pos.
/// Mirrors write_varint so the decoder recovers the exact encoded integers.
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

/// Serializes a mark list into a compact block: n, mark count, then value and count deltas.
/// Deltas keep varints short, letting about 250 marks fit in the 16 kB budget.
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

/// Decodes one statistics block back into its marks, each tagged with n.
/// The estimate step uses the recovered (value, count) marks to bound the answer.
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

/// Debug helper: checks that marks never miss the true cardinality for any x.
/// Reports violations and expected scores over all rows and all distinct values.
fn check_marks(sorted: &[u32], marks: &[(u32, (u32, u32))]) {
    let per_row: Vec<u32> = sorted.to_vec();
    let mut per_distinct = per_row.clone();
    per_distinct.dedup();

    let (violations, score) = measure(sorted, marks, &per_row);
    eprintln!("  per row:      violations = {violations}, score = {score:.2}");
    let (violations, score) = measure(sorted, marks, &per_distinct);
    eprintln!("  per distinct: violations = {violations}, score = {score:.2}");
}

/// Checks HAVING bounds over sampled row-derived filter and group-sum thresholds.
/// Reports missed bounds and the mean query score across all column-role combinations.
fn check_having(table: &Table, num_lines: usize, num_levels: usize) {
    let mut violations = 0;
    let mut score_sum = 0.0;
    let mut cases = 0;

    for filter_column in 0..NUM_COLUMNS {
        for group_column in 0..NUM_COLUMNS {
            for sum_column in 0..NUM_COLUMNS {
                let (filter, group, sum) = (
                    table.columns[filter_column],
                    table.columns[group_column],
                    table.columns[sum_column],
                );
                let mut sorted_filter = filter.to_vec();
                sorted_filter.sort_unstable();

                let lines = line_positions(&sorted_filter, num_lines);
                let mut xs = filter.to_vec();
                xs.sort_unstable();
                xs.dedup();
                let step = (xs.len() / 256).max(1);

                let mut sizes = Vec::with_capacity(lines.len());
                let mut levels = Vec::with_capacity(lines.len());
                let line_sums: Vec<Vec<u64>> = lines
                    .iter()
                    .map(|&line| group_sums(filter, group, sum, line))
                    .collect();
                let range = sum_range(&line_sums);
                for sums in &line_sums {
                    sizes.push(sums.len());
                    levels.push(pick_levels(sums, num_levels, range));
                }

                for &x in xs.iter().step_by(step) {
                    let sums = group_sums(filter, group, sum, Some(x));
                    let mut ys = sums.clone();
                    ys.extend(sums.iter().map(|&value| value.saturating_sub(1)));
                    ys.push(0);
                    ys.sort_unstable();
                    ys.dedup();

                    for y in ys {
                        let truth = sums.iter().filter(|&&value| value > y).count() as u64;
                        let (lower, upper) = having_bounds(&lines, &levels, &sizes, x, y);
                        cases += 1;
                        if lower > truth || truth > upper {
                            violations += 1;
                        } else {
                            score_sum += 1.0
                                + (truth as f64 + 1.0)
                                    / (truth as f64 + 1.0 + (upper - lower) as f64);
                        }
                    }
                }
            }
        }
    }

    let score = if cases == 0 {
        0.0
    } else {
        50.0 * score_sum / cases as f64
    };
    eprintln!("having {num_lines} x {num_levels}: violations = {violations}, score = {score:.2}");
}

/// Evaluates the bounds of marks against the true counts for a set of x values.
/// Returns the number of misses and the average workload score (0..100) for debugging.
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

/// Estimates the (lower, upper) answer cardinality for a query from the statistics.
/// Picks the filter block when the group column is unique, otherwise the pair block, then bounds via marks.
pub fn estimate(statistics: &[u8], query: &Query) -> (u64, u64) {
    let f = query.filter_column;
    let g = query.group_column;
    let block_index: usize = if statistics[UNIQUE_FLAGS + g] == 1 {
        f
    } else {
        NUM_COLUMNS + f * NUM_COLUMNS + g
    };

    let marks = decode_marks(block_at(statistics, block_index));
    // Bounds on the number of groups that survive the filter, before HAVING.
    let (l, u) = bounds_from_marks(&marks, query.filter_constant);
    let (l, u) = (l as u64, u as u64);

    // Sums are positive, so y = 0 keeps every surviving group.
    if query.having_constant == 0 {
        return (l, u);
    }
    if statistics[NUM_LINES_AT] == 0 {
        return (0, u);
    }

    let (lower, upper) = having_from_statistics(statistics, query);
    // HAVING only removes groups, so `u` is an upper bound here too.
    (lower, upper.min(u))
}

/// Block indices of the HAVING data, in the order `encode_having_blocks` writes them.
fn line_block_index(f: usize) -> usize {
    NUM_BLOCKS + f
}

fn size_block_index(f: usize, g: usize) -> usize {
    NUM_BLOCKS + NUM_COLUMNS + f * NUM_COLUMNS + g
}

fn code_block_index(f: usize, g: usize, s: usize) -> usize {
    NUM_BLOCKS + NUM_COLUMNS + NUM_COLUMNS * NUM_COLUMNS + (f * NUM_COLUMNS + g) * NUM_COLUMNS + s
}

/// Decodes the HAVING data of the query's (filter, group, sum) columns and bounds the answer.
fn having_from_statistics(statistics: &[u8], query: &Query) -> (u64, u64) {
    let (f, g, s) = (query.filter_column, query.group_column, query.sum_column);
    let num_levels = statistics[NUM_LEVELS_AT] as usize;

    let lines = decode_lines(block_at(statistics, line_block_index(f)));
    // Duplicate lines were dropped, so count the decoded ones rather than trust num_lines.
    let sizes = decode_group_sizes(block_at(statistics, size_block_index(f, g)), lines.len());
    let levels = decode_line_codes(
        block_at(statistics, code_block_index(f, g, s)),
        &sizes,
        num_levels,
    );

    having_bounds(
        &lines,
        &levels,
        &sizes,
        query.filter_constant,
        query.having_constant,
    )
}

/// Process a block at `block_idx` in the `estimate(statistics: &[u8], query: &Query)`
fn block_at(statistics: &[u8], block_idx: usize) -> &[u8] {
    let mut offset = HEADER_LEN;
    let mut block = &statistics[0..0];
    for index in 0..=block_idx {
        let length_at = BLOCK_LENGTHS + 2 * index;
        let length = u16::from_le_bytes(statistics[length_at..length_at + 2].try_into().unwrap());
        block = &statistics[offset..offset + length as usize];
        offset += length as usize;
    }
    block
}

/// Counts how many entries of a sorted slice are strictly greater than x.
/// Gives the true filter cardinality used to build marks and to check their bounds.
fn count_greater(sorted: &[u32], x: u32) -> usize {
    let idx = sorted.partition_point(|&v| v <= x);
    sorted.len() - idx
}

/// Lists the counts k for which a mark is stored: 1, 2, 3, then ~ratio apart up to n.
/// These ranks space marks evenly in count space so bounds stay tight near both ends.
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

/// Builds the sorted mark list for one sorted array: min, counted ranks at the chosen ratio, and max.
/// Duplicate values at neighboring ranks are merged, and every mark stores n alongside (value, count).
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

/// Bounds the number of entries greater than x using the surrounding marks.
/// Returns an exact value on a mark, (n, n) below the min mark, and a tight [l, u] in between.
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

/// A column read as groups: `ids[row]` is the group of a row, numbered 0..count in value order.
/// Per-group results can then live in plain arrays, much faster than a hash map.
struct Groups {
    ids: Vec<u32>,
    count: usize,
}

/// Numbers the distinct values of a column; `sorted` is the same column in ascending order.
fn number_groups(column: &[u32], sorted: &[u32]) -> Groups {
    let mut distinct = sorted.to_vec();
    distinct.dedup();
    let ids = column
        .iter()
        .map(|value| distinct.partition_point(|other| other < value) as u32)
        .collect();
    Groups {
        ids,
        count: distinct.len(),
    }
}

/// Finds the maximum filter value for each group and returns the maxima sorted ascending.
/// Used as the distribution for the group workload so bounds count groups surviving the filter.
fn group_maxima(filter: &[u32], group: &Groups) -> Vec<u32> {
    let mut maxima = vec![0; group.count];
    for (&value, &id) in filter.iter().zip(&group.ids) {
        let max = &mut maxima[id as usize];
        *max = value.max(*max);
    }
    maxima.sort_unstable();
    maxima
}

const NUM_LINES: usize = 8;
const NUM_LEVELS: usize = 12;

/// Produces the x thresholds ("lines") of the having grid, strictly increasing.
/// None keeps all rows, Some(x) keeps rows with c > x at ranks n/8..7n/8 of the filter column.
fn line_positions(sorted_filter: &[u32], num_lines: usize) -> Vec<Option<u32>> {
    let n = sorted_filter.len();
    let mut lines = vec![None];
    if n == 0 {
        return lines;
    }
    for i in 1..num_lines {
        let value = sorted_filter[n * i / num_lines];
        if lines.last() != Some(&Some(value)) {
            lines.push(Some(value));
        }
    }
    lines
}

/// Splits the row numbers by the last line they pass: rows[i] pass line i but not line i + 1.
fn rows_by_line(filter: &[u32], lines: &[Option<u32>]) -> Vec<Vec<u32>> {
    let mut rows = vec![Vec::new(); lines.len()];
    for (row, &value) in filter.iter().enumerate() {
        // The `None` line is first and every row passes it, so the index is at least 1.
        let passed = lines.partition_point(|line| line.is_none_or(|x| x < value));
        rows[passed - 1].push(row as u32);
    }
    rows
}

/// The sorted per-group SUMs of every line of one (filter, group, sum) triple, in one pass over
/// the rows: from the strictest line to `None`, each line only adds the rows it keeps in addition.
fn line_sums(rows: &[Vec<u32>], group: &Groups, sum: &[u32]) -> Vec<Vec<u64>> {
    let mut totals = vec![0u64; group.count];
    let mut has_rows = vec![false; group.count];
    let mut result = vec![Vec::new(); rows.len()];
    for (line, line_rows) in rows.iter().enumerate().rev() {
        for &row in line_rows {
            let id = group.ids[row as usize] as usize;
            totals[id] += sum[row as usize] as u64;
            has_rows[id] = true;
        }
        let mut sums: Vec<u64> = totals
            .iter()
            .zip(&has_rows)
            .filter(|&(_, &has_rows)| has_rows)
            .map(|(&total, _)| total)
            .collect();
        sums.sort_unstable();
        result[line] = sums;
    }
    result
}

/// Debug helper: the sorted per-group SUMs of the rows passing one line, computed the plain way.
/// The checks compare it with the faster `line_sums`.
fn group_sums(filter: &[u32], group: &[u32], sum: &[u32], line: Option<u32>) -> Vec<u64> {
    let mut map: HashMap<u32, u64> = HashMap::new();
    for i in 0..filter.len() {
        if let Some(limit) = line {
            if filter[i] <= limit {
                continue;
            }
        }
        *map.entry(group[i]).or_insert(0) += sum[i] as u64;
    }
    let mut result: Vec<u64> = map.into_values().collect();
    result.sort_unstable();
    result
}

/// The smallest and largest SUM over all lines of one (filter, group, sum) triple: the one log
/// scale its codes share. (0, 0) when every line is empty.
fn sum_range(line_sums: &[Vec<u64>]) -> (u64, u64) {
    let min = line_sums.iter().filter_map(|sums| sums.first()).min();
    let max = line_sums.iter().filter_map(|sums| sums.last()).max();
    (min.copied().unwrap_or(0), max.copied().unwrap_or(0))
}

/// Picks quantile marks and their conservative decoded SUM intervals from sorted group sums.
/// Uses the same byte quantization as HAVING blocks so encode/decode comparisons are exact.
fn pick_levels(sums: &[u64], num_levels: usize, range: (u64, u64)) -> Vec<(usize, (u64, u64))> {
    let sums_len = sums.len();
    if sums_len == 0 {
        return Vec::new();
    }
    let (min, max) = range;

    level_positions(sums_len, num_levels)
        .into_iter()
        .map(|pos| {
            let code = encode_sum(sums[pos], min, max);
            (pos, (decode_lo(code, min, max), decode_hi(code, min, max)))
        })
        .collect()
}

/// Bounds (lower, upper) on the number of groups of one line whose SUM is greater than y.
/// Rank marks provide conservative bounds between sampled cumulative-sum levels.
fn line_bounds(levels: &[(usize, (u64, u64))], m: usize, y: u64) -> (u64, u64) {
    if levels.is_empty() {
        return (0, 0);
    }

    // Upper bound: every group up to the last level whose hi <= y has SUM <= y.
    let proven_at_most_y = levels.partition_point(|&(_, (_, hi))| hi <= y);
    let upper = match proven_at_most_y {
        0 => m,
        count => m - 1 - levels[count - 1].0,
    };

    // Lower bound: every group from the first level whose lo > y on has SUM > y.
    let not_proven_above_y = levels.partition_point(|&(_, (lo, _))| lo <= y);
    let lower = match levels.get(not_proven_above_y) {
        Some(&(pos, _)) => m - pos,
        None => 0,
    };

    (lower as u64, upper as u64)
}

// HAVING data, split by who shares it:
//   per filter column f:    the line values                 -> encode_lines / decode_lines
//   per pair (f, g):        the number of groups of a line  -> encode_group_sizes / decode_group_sizes
//   per triple (f, g, s):   one min and max, then the codes of each line -> encode_line_codes / decode_line_codes

/// Writes the `Some(x)` values of `lines` (the `None` line is implicit, always first):
/// how many there are, then each value as the difference to the previous one.
fn encode_lines(lines: &[Option<u32>]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let values: Vec<u32> = lines.iter().flatten().copied().collect();
    write_varint(&mut out, values.len() as u32);
    let mut prev = 0;
    for &v in &values {
        write_varint(&mut out, v - prev);
        prev = v;
    }
    out
}

/// Inverse of `encode_lines`: returns the lines with `None` first.
fn decode_lines(block: &[u8]) -> Vec<Option<u32>> {
    let mut pos = 0;
    let count = read_varint(block, &mut pos);
    let mut lines = vec![None];
    let mut prev = 0;
    for _ in 0..count {
        prev += read_varint(block, &mut pos);
        lines.push(Some(prev));
    }
    lines
}

/// The number of groups left after each line: those whose largest filter value passes it.
fn groups_per_line(maxima: &[u32], lines: &[Option<u32>]) -> Vec<usize> {
    lines
        .iter()
        .map(|line| line.map_or(maxima.len(), |x| count_greater(maxima, x)))
        .collect()
}

/// For one (f, g): the number of groups left after each line, as varints.
fn encode_group_sizes(maxima: &[u32], lines: &[Option<u32>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(lines.len());
    for size in groups_per_line(maxima, lines) {
        write_varint(&mut out, size as u32);
    }
    out
}

/// Decodes the number of groups for each line from a varint-encoded buffer.
/// Returns a Vec of group counts, one per line.
fn decode_group_sizes(block: &[u8], num_lines: usize) -> Vec<usize> {
    let mut pos = 0;
    let mut num_groups = Vec::with_capacity(num_lines);
    for _ in 0..num_lines {
        let count = read_varint(block, &mut pos) as usize;
        num_groups.push(count);
    }
    num_groups
}

/// For one (f, g, s): one min and max SUM (varint u64), then per line one code byte per level.
/// Lines without groups write nothing. The sizes come from `encode_group_sizes`, not from here.
fn encode_line_codes(line_sums: &[Vec<u64>], num_levels: usize) -> Vec<u8> {
    let (min_sum, max_sum) = sum_range(line_sums);

    let mut out: Vec<u8> = Vec::with_capacity(2 * 10 + line_sums.len() * num_levels);
    // All lines empty: nothing to write, the sizes already say so.
    if line_sums.iter().all(|sums| sums.is_empty()) {
        return out;
    }
    write_varint_u64(&mut out, min_sum);
    write_varint_u64(&mut out, max_sum);
    for sorted_sums in line_sums {
        for pos in level_positions(sorted_sums.len(), num_levels) {
            out.push(encode_sum(sorted_sums[pos], min_sum, max_sum));
        }
    }
    out
}

/// Decodes the shared min/max and the code bytes from a buffer using known group sizes.
/// Returns the decoded levels for each line, matching encode_line_codes.
fn decode_line_codes(
    block: &[u8],
    sizes: &[usize],
    num_levels: usize,
) -> Vec<Vec<(usize, (u64, u64))>> {
    let mut pos = 0;
    let mut result = Vec::with_capacity(sizes.len());
    // The range shared by all lines, absent when they are all empty.
    let (mut min_sum, mut max_sum) = (0, 0);
    if sizes.iter().any(|&size| size > 0) {
        min_sum = read_varint_u64(block, &mut pos);
        max_sum = read_varint_u64(block, &mut pos);
    }
    for &size in sizes {
        if size == 0 {
            result.push(Vec::new());
            continue;
        }
        let mut levels = Vec::with_capacity(num_levels);
        for rank in level_positions(size, num_levels) {
            let code = block[pos];
            pos += 1;
            levels.push((
                rank,
                (
                    decode_lo(code, min_sum, max_sum),
                    decode_hi(code, min_sum, max_sum),
                ),
            ));
        }
        result.push(levels);
    }
    result
}

/// Debug check: encodes and decodes lines, group sizes and line codes for all (f, g, s) triples.
/// Asserts that round-trip results match direct computation for every line.
fn check_split_encoding(table: &Table, num_lines: usize, num_levels: usize) {
    for filter_column in 0..NUM_COLUMNS {
        let filter = table.columns[filter_column];
        let mut sorted_filter = filter.to_vec();
        sorted_filter.sort_unstable();
        let lines = line_positions(&sorted_filter, num_lines);
        assert_eq!(decode_lines(&encode_lines(&lines)), lines, "lines mismatch");
        let rows = rows_by_line(filter, &lines);

        for group_column in 0..NUM_COLUMNS {
            let mut sorted_group = table.columns[group_column].to_vec();
            sorted_group.sort_unstable();
            let groups = number_groups(table.columns[group_column], &sorted_group);
            let maxima = group_maxima(filter, &groups);

            for sum_column in 0..NUM_COLUMNS {
                let group = table.columns[group_column];
                let sum = table.columns[sum_column];

                // Encode and decode group sizes
                let sizes_enc = encode_group_sizes(&maxima, &lines);
                let sizes = decode_group_sizes(&sizes_enc, lines.len());

                // Encode and decode line codes
                let codes_enc = encode_line_codes(&line_sums(&rows, &groups, sum), num_levels);
                let levels = decode_line_codes(&codes_enc, &sizes, num_levels);

                // Direct computation for comparison
                let mut expected_sizes = Vec::with_capacity(lines.len());
                let mut expected_levels = Vec::with_capacity(lines.len());
                let expected_sums: Vec<Vec<u64>> = lines
                    .iter()
                    .map(|&line| group_sums(filter, group, sum, line))
                    .collect();
                let range = sum_range(&expected_sums);
                for sums in &expected_sums {
                    expected_sizes.push(sums.len());
                    expected_levels.push(pick_levels(sums, num_levels, range));
                }

                assert_eq!(sizes, expected_sizes, "group sizes mismatch");
                assert_eq!(levels, expected_levels, "levels mismatch");
            }
        }
    }
}

/// Position of v on the log scale between min and max, in [0, 1] (needs max > min).
fn log_position(v: u64, min: u64, max: u64) -> f64 {
    let low = ((min + 1) as f64).ln();
    let high = ((max + 1) as f64).ln();
    (((v + 1) as f64).ln() - low) / (high - low)
}

/// The value at position p of the log scale, the inverse of `log_position` (needs max > min).
fn log_value(p: f64, min: u64, max: u64) -> f64 {
    let low = ((min + 1) as f64).ln();
    let high = ((max + 1) as f64).ln();
    (low + p * (high - low)).exp() - 1.0
}

/// Compresses a SUM in [min, max] into one byte: 256 steps on a log scale, so small SUMs
/// (where one unit is a large relative change) get finer steps than large ones.
fn encode_sum(v: u64, min: u64, max: u64) -> u8 {
    if max <= min {
        return 0;
    }
    (log_position(v, min, max) * 255.0)
        .floor()
        .clamp(0.0, 255.0) as u8
}

/// A value <= every SUM that `encode_sum` maps to `code`: the proof that SUM > y needs a lower
/// value. The 1 of slack covers floating point rounding.
fn decode_lo(code: u8, min: u64, max: u64) -> u64 {
    if max <= min {
        return min;
    }
    let value = log_value(code as f64 / 255.0, min, max).floor() - 1.0;
    (value.max(min as f64) as u64).clamp(min, max)
}

/// A value >= every SUM that `encode_sum` maps to `code`: the proof that SUM <= y needs a higher
/// value.
fn decode_hi(code: u8, min: u64, max: u64) -> u64 {
    if max <= min {
        return min;
    }
    let value = log_value((code as f64 + 1.0) / 255.0, min, max).ceil() + 1.0;
    (value.max(min as f64) as u64).clamp(min, max)
}

/// Combines the two neighboring filter lines to bound groups for an arbitrary x and SUM threshold y.
/// Uses the less-filtered line for the upper bound and the more-filtered line for the lower bound.
fn having_bounds(
    lines: &[Option<u32>],
    levels: &[Vec<(usize, (u64, u64))>],
    sizes: &[usize],
    x: u32,
    y: u64,
) -> (u64, u64) {
    if lines.is_empty() {
        return (0, 0);
    }

    let idx = lines.partition_point(|line| line.is_none_or(|value| value <= x));
    if idx > 0 && lines[idx - 1] == Some(x) {
        return line_bounds(&levels[idx - 1], sizes[idx - 1], y);
    }
    if idx == lines.len() {
        let (_, upper) = line_bounds(&levels[idx - 1], sizes[idx - 1], y);
        return (0, upper);
    }

    let (_, upper) = line_bounds(&levels[idx - 1], sizes[idx - 1], y);
    let (lower, _) = line_bounds(&levels[idx], sizes[idx], y);
    (lower, upper)
}

/// Calculate positions for levels
/// loop over m elements and calculate the position of level k
/// The ranks (0-based, increasing, no duplicates) of the `num_levels` levels of a line with
/// `num_groups` groups, evenly spread from the smallest group (0) to the largest (num_groups - 1).
/// The decoder recomputes them with this function, because only the codes are stored.
fn level_positions(num_groups: usize, num_levels: usize) -> Vec<usize> {
    if num_groups == 0 {
        return Vec::new();
    }
    let mut result: Vec<usize> = (0..num_levels)
        .map(|i| i * (num_groups - 1) / (num_levels - 1).max(1))
        .collect();
    result.dedup();
    result
}
