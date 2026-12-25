//! Statistics for `SELECT g FROM t WHERE c > x GROUP BY g HAVING SUM(s) > y`, in 16 KiB.
//!
//! For every pair (filter c, group g) the statistics keep two kinds of facts:
//!
//! 1. Chunks: the largest filter value of some groups, so `x` tells how many groups have a
//!    row above it (the answer of a `group` query), with a proven lower and upper bound.
//! 2. A grid: for some lines (the rows above an x mark) and some y marks, how many groups have
//!    a SUM above the mark. A count only grows with more rows and only shrinks with a larger y,
//!    so the grid cells around a query give a proven lower and upper bound of its answer.
//!
//! `estimate` also interpolates the grid to guess the answer inside the proven range, and a
//! window chosen by the build (on test queries it asks itself) moves the answer from the guess
//! towards the proven bounds. Everything is written by an adaptive range coder.
//!
//! Layout of the file: numbers of the format, statistics and their coding, estimate, build.

use crate::query::Query;
use crate::table::{NUM_COLUMNS, Table};

const N: usize = NUM_COLUMNS;
/// Group maxima per (filter, group) pair.
const NUM_CHUNKS: usize = 160;
/// The same if every row is its own group: such a pair answers the filter queries.
const UNIQUE_CHUNKS: usize = 800;
/// Columns with at most this many values store their exact row counts.
const NUM_VALUES: usize = 256;
/// x marks (lines) per filter column.
const NUM_LINES: usize = 16;
/// A grid with fewer y marks is hardly useful: use fewer chunks to make room.
const MIN_MARKS: usize = 10;
/// y marks to choose from per (group, sum) pair.
const MAX_MARKS: usize = 255;
/// Precision of the y marks: bits of a sum that are kept.
const SUM_BITS: u32 = 10;
/// Precision of the counts in the grid; counts below 2^COUNT_BITS stay exact.
const COUNT_BITS: u32 = 4;
/// Group columns with more different values get fewer y marks.
const MANY_GROUPS: usize = 3000;
/// Test queries between two x marks, and y values for each of them.
const TRAIN_X: usize = 6;
const TRAIN_Y: f64 = 32.0;
/// Test queries used to choose one window, and the score a miss costs there.
const MAX_TESTS: usize = 400;
const MISS_PENALTY: f64 = 5.0;
/// Levels of a window side, written with 4 bits.
const WINDOW_LEVELS: u8 = 16;
/// Bytes kept free, because the size of the final statistics may differ by a few bytes.
const SAFETY_BYTES: usize = 8;

// ---------------------------------------------------------------- range coder

/// Encoder and decoder share one interface, so one function describes the format in both
/// directions: the encoder writes the bit it is given, the decoder ignores it and returns the read one.
trait Coder {
    fn bit(&mut self, chance: &mut Chance, bit: bool) -> bool;
    fn raw_bit(&mut self, bit: bool) -> bool;
}

/// Adaptive probability of a zero bit. It learns fast from the first bits and slowly later.
#[derive(Clone, Copy)]
struct Chance {
    zero: u16,
    seen: u16,
}

impl Chance {
    const MEMORY: u16 = 25;
    const ONE: u32 = 1 << 16;
    const NEW: Chance = Chance {
        zero: 1 << 15,
        seen: 0,
    };

    /// Size of the zero part of `range`; both parts stay positive.
    fn split(self, range: u32) -> u32 {
        (range >> 16) * (self.zero as u32).clamp(64, Self::ONE - 64)
    }

    fn learn(&mut self, bit: bool) {
        let rate = self.seen as f32 + 1.6;
        let target = if bit { 0.0 } else { 65535.0 };
        self.zero = (self.zero as f32 + (target - self.zero as f32) / rate) as u16;
        self.seen = (self.seen + 1).min(Self::MEMORY);
    }
}

struct Encoder {
    low: u64,
    range: u32,
    cache: u8,
    pending: u64,
    out: Vec<u8>,
}

impl Encoder {
    fn new() -> Self {
        Encoder {
            low: 0,
            range: u32::MAX,
            cache: 0,
            pending: 1,
            out: Vec::new(),
        }
    }

    /// Writes the top byte of `low`, resolving a carry into the bytes held back.
    fn shift(&mut self) {
        if self.low < 0xff00_0000 || self.low >= 1 << 32 {
            let carry = (self.low >> 32) as u8;
            self.out.push(self.cache.wrapping_add(carry));
            for _ in 1..self.pending {
                self.out.push(0xffu8.wrapping_add(carry));
            }
            self.pending = 0;
            self.cache = (self.low >> 24) as u8;
        }
        self.pending += 1;
        self.low = (self.low & 0x00ff_ffff) << 8;
    }

    fn normalize(&mut self) {
        while self.range < 1 << 24 {
            self.range <<= 8;
            self.shift();
        }
    }

    fn finish(mut self) -> Vec<u8> {
        for _ in 0..5 {
            self.shift();
        }
        self.out
    }
}

impl Coder for Encoder {
    fn bit(&mut self, chance: &mut Chance, bit: bool) -> bool {
        let zero = chance.split(self.range);
        if bit {
            self.low += zero as u64;
            self.range -= zero;
        } else {
            self.range = zero;
        }
        chance.learn(bit);
        self.normalize();
        bit
    }

    fn raw_bit(&mut self, bit: bool) -> bool {
        self.range >>= 1;
        if bit {
            self.low += self.range as u64;
        }
        self.normalize();
        bit
    }
}

struct Decoder<'a> {
    code: u32,
    range: u32,
    input: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn new(input: &'a [u8]) -> Self {
        let mut decoder = Decoder {
            code: 0,
            range: u32::MAX,
            input,
            pos: 1,
        };
        for _ in 0..4 {
            decoder.next_byte();
        }
        decoder
    }

    fn next_byte(&mut self) {
        let byte = self.input.get(self.pos).copied().unwrap_or(0);
        self.code = self.code << 8 | byte as u32;
        self.pos += 1;
    }

    fn take(&mut self, zero: u32, rest: u32) -> bool {
        let bit = self.code >= zero;
        if bit {
            self.code -= zero;
            self.range = rest;
        } else {
            self.range = zero;
        }
        while self.range < 1 << 24 {
            self.range <<= 8;
            self.next_byte();
        }
        bit
    }
}

impl Coder for Decoder<'_> {
    fn bit(&mut self, chance: &mut Chance, _: bool) -> bool {
        let zero = chance.split(self.range);
        let bit = self.take(zero, self.range - zero);
        chance.learn(bit);
        bit
    }

    fn raw_bit(&mut self, _: bool) -> bool {
        let half = self.range >> 1;
        self.take(half, half)
    }
}

/// Adaptive model of one kind of number: its bit width and its two highest bits after the
/// leading one are modelled, the remaining bits are written as they are.
#[derive(Clone)]
struct Number {
    width: [Chance; 64],
    first: [Chance; 64],
    second: [[Chance; 2]; 64],
}

impl Number {
    fn new() -> Self {
        Number {
            width: [Chance::NEW; 64],
            first: [Chance::NEW; 64],
            second: [[Chance::NEW; 2]; 64],
        }
    }

    fn many(count: usize) -> Vec<Number> {
        vec![Number::new(); count]
    }

    fn unsigned(&mut self, coder: &mut impl Coder, value: u64) -> u64 {
        let bits = bit_width(value);
        let mut width = 0;
        while width < 63 && coder.bit(&mut self.width[width], bits > width) {
            width += 1;
        }
        if width < 2 {
            return width as u64;
        }
        let mut result = 1;
        for i in (0..width - 1).rev() {
            let bit = value >> i & 1 == 1;
            let bit = match width - 2 - i {
                0 => coder.bit(&mut self.first[width], bit),
                1 => coder.bit(&mut self.second[width][(result & 1) as usize], bit),
                _ => coder.raw_bit(bit),
            };
            result = result << 1 | bit as u64;
        }
        result
    }
}

fn bit_width(value: u64) -> usize {
    (64 - value.leading_zeros()) as usize
}

// ---------------------------------------------------------------- numbers of the format

/// Keeps the `bits` highest bits of a number. The result is a code that keeps the order of
/// the numbers; numbers below 2^bits keep their value.
fn round_code(number: u64, bits: u32) -> u32 {
    let shift = bit_width(number).saturating_sub(bits as usize) as u32;
    (shift << (bits - 1)) + (number >> shift) as u32
}

/// The smallest number that has this code.
fn smallest_with_code(code: u32, bits: u32) -> u64 {
    let shift = (code >> (bits - 1)).max(1) - 1;
    ((code - (shift << (bits - 1))) as u64) << shift
}

fn sum_code(sum: u64) -> u32 {
    round_code(sum, SUM_BITS)
}

fn smallest_sum(code: u32) -> u64 {
    smallest_with_code(code, SUM_BITS)
}

fn count_code(count: u32) -> u32 {
    round_code(count as u64, COUNT_BITS)
}

/// The largest count with this code is `smallest_count(code + 1) - 1`.
fn smallest_count(code: u32) -> u32 {
    smallest_with_code(code, COUNT_BITS) as u32
}

/// Which of the `n` sorted group maxima chunk `k` of `chunks` keeps: every one at the start,
/// then fewer and fewer, so both small and large answers get tight bounds.
fn position(k: f64, n: f64, chunks: f64) -> u32 {
    let p = if n <= chunks {
        k
    } else {
        n.powf(k / (chunks - 1.0)) - 1.0
    };
    p.max(k).min(n - 1.0) as u32
}

/// Filtering and grouping by the same column is an unlikely query: it gets fewer lines.
fn line_step(filter: usize, group: usize) -> usize {
    if filter == group { 4 } else { 1 }
}

fn pair(filter: usize, group: usize) -> usize {
    filter * N + group
}

fn triple(filter: usize, group: usize, sum: usize) -> usize {
    pair(filter, group) * N + sum
}

fn window_index(filter: usize, group: usize, sum: usize, on_line: bool) -> usize {
    triple(filter, group, sum) * 2 + on_line as usize
}

// ---------------------------------------------------------------- statistics

/// Everything `estimate` knows about the table.
///
/// A *line* is a prefix of the rows ordered by a filter column, largest value first: the rows
/// with filter > `x_marks[i]`. Line number `x_marks.len()` holds all rows.
#[derive(Default)]
struct Statistics {
    num_rows: u32,
    /// Chunks kept per pair; smaller if there is no room for a grid otherwise.
    max_chunks: u32,
    min: [u32; N],
    distinct_count: [u32; N],
    /// Columns with few values: every value (descending) and the number of rows with a value
    /// at least as large.
    distinct_values: [Vec<u32>; N],
    row_counts: [Vec<u32>; N],
    x_marks: [Vec<u32>; N],
    /// [filter][group]: the largest filter value of some groups, descending. Chunk k holds the
    /// group at `position(k, ..)` of all groups ordered by that value.
    chunks: Vec<Vec<u32>>,
    /// [filter][group]: the exact number of groups on every line.
    line_groups: Vec<Vec<u32>>,
    /// [group][sum]: the y marks as `sum_code`, ascending.
    y_marks: Vec<Vec<u32>>,
    /// [filter][group][sum]: for every stored line and y mark, `count_code` of the number of
    /// groups with a sum code above the mark. Lines are stored from the strictest one.
    grid: Vec<Vec<u32>>,
    /// [filter][group][sum][on a line]: how far the answer is moved from the guess towards the
    /// guaranteed bounds, as a level for each side.
    windows: Vec<[u8; 2]>,
}

/// Adaptive models of the numbers in the statistics, one for every kind of number.
struct Models {
    header: Number,
    distinct_values: Vec<Number>,
    row_counts: Vec<Number>,
    x_marks: Vec<Number>,
    chunks: Vec<Number>,
    line_groups: Vec<Number>,
    y_marks: Vec<Number>,
    /// Grid counts that can take at most MAX_SMALL values, by (how many, last drop).
    small_counts: Vec<Number>,
    large_counts: Number,
}

impl Models {
    fn new() -> Self {
        Models {
            header: Number::new(),
            distinct_values: Number::many(LIST_CONTEXTS),
            row_counts: Number::many(LIST_CONTEXTS),
            x_marks: Number::many(LIST_CONTEXTS),
            chunks: Number::many(LIST_CONTEXTS),
            line_groups: Number::many(LIST_CONTEXTS),
            y_marks: Number::many(LIST_CONTEXTS),
            small_counts: Number::many(16 * 16),
            large_counts: Number::new(),
        }
    }
}

const LIST_CONTEXTS: usize = 13;
const MAX_SMALL: u32 = 32;

/// A sorted list as gaps. A gap is guessed from the size of the gap before it.
fn transfer_sorted<C: Coder>(
    c: &mut C,
    models: &mut [Number],
    list: &mut Vec<u32>,
    size: usize,
    ascending: bool,
) {
    list.resize(size, 0);
    let (mut last, mut width) = (0u32, 0usize);
    for i in 0..size {
        let up = i == 0 || ascending;
        let gap = if up {
            list[i].wrapping_sub(last)
        } else {
            last.wrapping_sub(list[i])
        };
        let gap = models[(i > 0) as usize + width.min(11)].unsigned(c, gap as u64) as u32;
        list[i] = if up {
            last.wrapping_add(gap)
        } else {
            last.wrapping_sub(gap)
        };
        last = list[i];
        width = if i == 0 { 0 } else { bit_width(gap as u64) };
    }
}

impl Statistics {
    /// Writes the statistics (encoder) or fills them (decoder).
    fn transfer<C: Coder>(&mut self, c: &mut C) {
        let mut models = Models::new();
        self.transfer_columns(c, &mut models);
        self.resize();
        for group in 0..N {
            self.transfer_group(c, &mut models, group);
        }
        self.transfer_windows(c);
    }

    fn resize(&mut self) {
        self.chunks.resize(N * N, Vec::new());
        self.line_groups.resize(N * N, Vec::new());
        self.y_marks.resize(N * N, Vec::new());
        self.grid.resize(N * N * N, Vec::new());
    }

    fn transfer_columns<C: Coder>(&mut self, c: &mut C, models: &mut Models) {
        self.num_rows = models.header.unsigned(c, self.num_rows as u64) as u32;
        self.max_chunks = models.header.unsigned(c, self.max_chunks as u64) as u32;
        for col in 0..N {
            self.min[col] = models.header.unsigned(c, self.min[col] as u64) as u32;
            self.distinct_count[col] =
                models.header.unsigned(c, self.distinct_count[col] as u64) as u32;
            let few = self.distinct_count[col] as usize <= NUM_VALUES;
            let size = if few {
                self.distinct_count[col] as usize
            } else {
                0
            };
            transfer_sorted(
                c,
                &mut models.distinct_values,
                &mut self.distinct_values[col],
                size,
                false,
            );
            transfer_sorted(
                c,
                &mut models.row_counts,
                &mut self.row_counts[col],
                size,
                true,
            );
            let num_marks = models.header.unsigned(c, self.x_marks[col].len() as u64) as usize;
            transfer_sorted(
                c,
                &mut models.x_marks,
                &mut self.x_marks[col],
                num_marks,
                false,
            );
        }
    }

    /// Chunks and line counts of a group column, then its y marks and grids for every sum.
    fn transfer_group<C: Coder>(&mut self, c: &mut C, models: &mut Models, group: usize) {
        for filter in 0..N {
            let size = self.num_chunks(group);
            transfer_sorted(
                c,
                &mut models.chunks,
                &mut self.chunks[pair(filter, group)],
                size,
                false,
            );
            let size = self.x_marks[filter].len() + 1;
            transfer_sorted(
                c,
                &mut models.line_groups,
                &mut self.line_groups[pair(filter, group)],
                size,
                true,
            );
        }
        for sum in 0..N {
            let marks = &mut self.y_marks[group * N + sum];
            let num_marks = models.header.unsigned(c, marks.len() as u64) as usize;
            transfer_sorted(c, &mut models.y_marks, marks, num_marks, true);
            for filter in 0..N {
                let lines = &self.line_groups[pair(filter, group)];
                let counts = &mut self.grid[triple(filter, group, sum)];
                transfer_grid(
                    c,
                    models,
                    counts,
                    lines,
                    line_step(filter, group),
                    num_marks,
                );
            }
        }
    }

    fn transfer_windows<C: Coder>(&mut self, c: &mut C) {
        self.windows.resize(N * N * N * 2, [0; 2]);
        for window in &mut self.windows {
            for level in window {
                let mut value = 0;
                for bit in (0..4).rev() {
                    value = value << 1 | c.raw_bit(*level >> bit & 1 == 1) as u8;
                }
                *level = value;
            }
        }
    }

    /// Number of chunks of a group column. A unique group column answers the filter queries,
    /// so a long list is worth its space there.
    fn num_chunks(&self, group: usize) -> usize {
        let groups = self.distinct_count[group] as usize;
        let limit = if groups == self.num_rows as usize {
            UNIQUE_CHUNKS
        } else {
            NUM_CHUNKS
        };
        groups.min(self.max_chunks as usize).min(limit)
    }
}

/// The grid of one (filter, group, sum): `num_marks` counts for every stored line. A count lies
/// between the count of the line before (fewer rows) and of the mark before (smaller y), so only
/// the distance to the first of them is written.
fn transfer_grid<C: Coder>(
    c: &mut C,
    models: &mut Models,
    counts: &mut Vec<u32>,
    line_groups: &[u32],
    step: usize,
    num_marks: usize,
) {
    counts.resize(((line_groups.len() - 1) / step + 1) * num_marks, 0);
    let mut at = 0;
    let mut groups_before = 0u32; // all groups of the line before
    let mut line = (line_groups.len() - 1) % step;
    while line < line_groups.len() {
        let all_groups = count_code(line_groups[line]);
        let (mut high, mut high_before) = (all_groups, groups_before);
        for _ in 0..num_marks {
            let low = if line >= step {
                counts[at - num_marks]
            } else {
                0
            };
            let max = high.saturating_sub(low);
            // How much the line before fell between the same two marks: this line often does the same.
            let fall = if line >= step {
                high_before.saturating_sub(low)
            } else {
                0
            };
            let above = counts[at].saturating_sub(low) as u64;
            let above = if max == 0 {
                0
            } else if max < MAX_SMALL {
                let context = max.min(15) * 16 + fall.min(15);
                models.small_counts[context as usize].unsigned(c, above) as u32
            } else {
                models.large_counts.unsigned(c, above) as u32
            };
            counts[at] = low + above;
            high = counts[at];
            high_before = low;
            at += 1;
        }
        groups_before = all_groups;
        line += step;
    }
}

// ---------------------------------------------------------------- estimate

/// What the statistics say about a query: the answer lies in `lower..=upper`, `guess` is
/// found by interpolation.
struct Range {
    lower: u32,
    upper: u32,
    guess: f64,
}

/// Monotone cubic interpolation between points 1 and 2 of four points; the outer points only
/// give the slopes (Fritsch-Carlson), so the curve never overshoots.
fn interpolate(xs: &[f64; 4], ys: &[f64; 4], has_first: bool, has_last: bool, x: f64) -> f64 {
    let width = xs[2] - xs[1];
    if width <= 0.0 {
        return ys[1];
    }
    let middle = (ys[2] - ys[1]) / width;
    let slope = |from: usize| {
        let (width_a, width_b) = (xs[from + 1] - xs[from], xs[from + 2] - xs[from + 1]);
        let slope_a = (ys[from + 1] - ys[from]) / width_a;
        let slope_b = (ys[from + 2] - ys[from + 1]) / width_b;
        if slope_a * slope_b <= 0.0 {
            return 0.0;
        }
        let (weight_a, weight_b) = (2.0 * width_b + width_a, width_b + 2.0 * width_a);
        (weight_a + weight_b) / (weight_a / slope_a + weight_b / slope_b)
    };
    let start = if has_first { slope(0) } else { middle };
    let end = if has_last { slope(1) } else { middle };
    let t = (x - xs[1]) / width;
    ys[1]
        + width
            * t
            * (start + t * (3.0 * middle - 2.0 * start - end + t * (start + end - 2.0 * middle)))
}

impl Statistics {
    /// Whether the grid has a line for exactly this x, so that nothing is guessed between lines.
    fn on_line(&self, filter: usize, group: usize, x: u32) -> bool {
        let marks = &self.x_marks[filter];
        let step = line_step(filter, group);
        let mut stored = (marks.len() % step..marks.len()).step_by(step);
        stored.any(|i| marks[i] == x) || x as u64 + 1 == self.min[filter] as u64
    }

    /// The range that is guaranteed to hold the answer, and a guess inside it.
    fn find_range(&self, query: &Query) -> Range {
        let (filter, group, sum) = (query.filter_column, query.group_column, query.sum_column);
        let (x, y) = (query.filter_constant, query.having_constant);
        let num_groups = self.distinct_count[group];
        let values = &self.chunks[pair(filter, group)];
        let at = |k: usize| position(k as f64, num_groups as f64, values.len() as f64);

        // Chunks: the groups whose largest filter value is above x.
        let chunk = values.partition_point(|&v| v > x);
        if chunk == 0 {
            return Range {
                lower: 0,
                upper: 0,
                guess: 0.0,
            };
        }
        let mut upper = if chunk < values.len() {
            at(chunk)
        } else {
            num_groups
        };
        let mut lower = if self.min[sum] as u64 > y {
            at(chunk - 1) + 1
        } else {
            0
        };

        // Columns with few values know their row counts exactly.
        let distinct = &self.distinct_values[filter];
        if !distinct.is_empty() {
            let passing = distinct.partition_point(|&v| v > x);
            let rows = if passing == 0 {
                0
            } else {
                self.row_counts[filter][passing - 1]
            };
            upper = upper.min(rows);
            if num_groups == self.num_rows && lower > 0 {
                lower = rows;
            }
        }

        // The grid: a line with fewer rows and a mark with a larger y give a lower bound,
        // a line with more rows and a mark with a smaller y give an upper bound.
        let y_marks = &self.y_marks[group * N + sum];
        let counts = &self.grid[triple(filter, group, sum)];
        let num_marks = y_marks.len();
        let code = sum_code(y);
        // A mark counts the groups with a larger code, which equals "SUM > y" only if y is the
        // last sum of its code.
        let last_of_code = sum_code(y + 1) != code;
        let easiest = if last_of_code {
            code
        } else {
            code.saturating_sub(1)
        };
        let num_easier = y_marks.partition_point(|&mark| mark <= easiest);
        let harder = y_marks.partition_point(|&mark| mark < code);

        let x_marks = &self.x_marks[filter];
        let line_groups = &self.line_groups[pair(filter, group)];
        let step = line_step(filter, group);
        let cell = |line: usize, mark: usize| counts[line / step * num_marks + mark];
        for line in 0..=x_marks.len() {
            let stored = (x_marks.len() - line) % step == 0;
            if line == x_marks.len() || x_marks[line] <= x {
                upper = upper.min(line_groups[line]);
                if stored && num_easier > 0 {
                    upper = upper.min(smallest_count(cell(line, num_easier - 1) + 1) - 1);
                }
            }
            if line < x_marks.len() && x_marks[line] >= x {
                if self.min[sum] as u64 > y {
                    lower = lower.max(line_groups[line]);
                }
                if stored && harder < num_marks {
                    lower = lower.max(smallest_count(cell(line, harder)));
                }
            }
        }
        let lower = lower.min(upper);

        // The guess lies between the corners of the grid cell around x and y. The place of x
        // comes from the groups that pass the filter, the place of y from the logarithm of the sums.
        let groups = if chunk < values.len() {
            let (from, to) = (at(chunk - 1) as f64 + 1.0, at(chunk) as f64);
            let (above, below) = (values[chunk - 1], values[chunk]);
            from + (to - from) * (above - x) as f64 / (above - below) as f64
        } else {
            num_groups as f64
        };
        let mut line = x_marks.partition_point(|&mark| mark > x);
        line += (x_marks.len() - line) % step; // the next stored line
        let groups_before = if line >= step {
            line_groups[line - step] as f64
        } else {
            0.0
        };
        let groups_after = line_groups[line] as f64;
        let x_place = if groups_after > groups_before {
            ((groups - groups_before) / (groups_after - groups_before)).clamp(0.0, 1.0)
        } else {
            1.0
        };

        // y lies between the marks `next - 1` and `next`; mark -1 stands for y = 0 and the counts
        // after the last mark are 0.
        let (next, num_marks) = (num_easier as i64, num_marks as i64);
        let mark_place = |mark: i64| {
            let sum_after = |mark: i64| smallest_sum(y_marks[mark as usize] + 1) as f64;
            let last = if num_marks > 0 {
                sum_after(num_marks - 1)
            } else {
                0.0
            };
            let sum = match mark {
                ..0 => 0.0,
                m if m < num_marks => sum_after(m),
                _ => 2.0 * last + 1.0,
            };
            (1.0 + sum).ln()
        };
        let (has_first, has_last) = (next > 0, next < num_marks);
        let places = [
            if has_first { mark_place(next - 2) } else { 0.0 },
            mark_place(next - 1),
            mark_place(next),
            if has_last { mark_place(next + 1) } else { 0.0 },
        ];
        let y_place = (y as f64 + 1.0).ln().max(places[1]).min(places[2]);

        // Number of groups on a stored line with SUM above the mark, as the middle of its count code.
        let count = |line: usize, mark: i64| -> f64 {
            if mark < 0 {
                return line_groups[line] as f64;
            }
            if mark >= num_marks {
                return 0.0;
            }
            let code = counts[line / step * num_marks as usize + mark as usize];
            (smallest_count(code) as f64 + smallest_count(code + 1) as f64 - 1.0) / 2.0
        };
        let count_at = |line: usize| {
            let counts = [
                if has_first {
                    count(line, next - 2)
                } else {
                    0.0
                },
                count(line, next - 1),
                count(line, next),
                if has_last { count(line, next + 1) } else { 0.0 },
            ];
            interpolate(&places, &counts, has_first, has_last, y_place)
        };
        let stricter = if line >= step {
            count_at(line - step)
        } else {
            0.0
        };
        let guess = stricter + (count_at(line) - stricter) * x_place;
        let guess = guess.max(lower as f64).min(upper as f64);
        Range {
            lower,
            upper,
            guess,
        }
    }
}

/// The answer between the guaranteed bounds, moved from the guess towards them by the levels of
/// the window: level 0 is the guess itself, the last level is the guaranteed bound.
fn apply_window(range: &Range, window: [u8; 2]) -> (u64, u64) {
    // A y that comes from the sum of a group counts at least that group.
    let least = range.lower.max(range.upper.min(1)) as f64;
    let most = range.upper as f64;
    let guess = range.guess.max(least).min(most);
    let reach = |level: u8| (level as f64 / (WINDOW_LEVELS - 1) as f64).powi(2);
    let lower = guess - (guess - least) * reach(window[0]);
    let upper = guess + (most - guess) * reach(window[1]);
    (lower.round() as u64, upper.round() as u64)
}

/// Score of the contest for one query that is hit, and `-miss_penalty` for a miss.
fn contest_score(answer: f64, (lower, upper): (u64, u64), miss_penalty: f64) -> f64 {
    if answer < lower as f64 || answer > upper as f64 {
        return -miss_penalty;
    }
    1.0 + (answer + 1.0) / (answer + 1.0 + (upper - lower) as f64)
}

// ---------------------------------------------------------------- build

/// A query that the build asks itself, with its true answer.
struct TestQuery {
    x: u32,
    y: u64,
    answer: u32,
    weight: f64,
}

/// What the grid of one (group, sum) can use, for every filter column.
#[derive(Default)]
struct Candidates {
    /// Marks as `sum_code`, descending, and how much each one is worth.
    marks: Vec<u32>,
    weights: Vec<f64>,
    /// [filter]: `count_code` of the groups above every mark, for every line.
    counts: [Vec<u32>; N],
    tests: [Vec<TestQuery>; N],
}

/// The columns in the form the build needs.
struct Input {
    /// [column]: the rows, largest value first.
    order: [Vec<u32>; N],
    /// [column]: the number of the group (value) of every row.
    group_index: [Vec<u32>; N],
    /// [filter][group]: the positions in `order[filter]` where a new group appears.
    first_rows: Vec<Vec<u32>>,
}

impl Input {
    fn new(table: &Table, stats: &mut Statistics) -> Self {
        let num_rows = table.num_rows();
        let mut order: [Vec<u32>; N] = Default::default();
        let mut group_index: [Vec<u32>; N] = Default::default();
        for col in 0..N {
            let column = table.columns[col];
            let mut keys: Vec<u64> = column
                .iter()
                .zip(0u64..)
                .map(|(&value, row)| (!value as u64) << 32 | row)
                .collect();
            keys.sort_unstable();
            order[col] = keys.iter().map(|&key| key as u32).collect();
            group_index[col] = vec![0; num_rows];
            stats.min[col] = column[order[col][num_rows - 1] as usize];
            for (i, &row) in order[col].iter().enumerate() {
                let value = column[row as usize];
                if i == 0 || value != column[order[col][i - 1] as usize] {
                    stats.distinct_count[col] += 1;
                    stats.distinct_values[col].push(value);
                    stats.row_counts[col].push(0);
                }
                *stats.row_counts[col].last_mut().unwrap() = i as u32 + 1;
                group_index[col][row as usize] = stats.distinct_count[col] - 1;
            }
        }
        let mut first_rows = Vec::new();
        for filter in 0..N {
            for group in 0..N {
                let mut seen = vec![false; stats.distinct_count[group] as usize];
                let mut firsts = Vec::new();
                for (i, &row) in order[filter].iter().enumerate() {
                    let index = group_index[group][row as usize] as usize;
                    if !seen[index] {
                        seen[index] = true;
                        firsts.push(i as u32);
                    }
                }
                first_rows.push(firsts);
            }
        }
        Input {
            order,
            group_index,
            first_rows,
        }
    }
}

/// How much a range of positions `from..to` of `total` is worth: marks get denser towards small
/// values, where a narrow answer has the most score at stake.
fn share(from: f64, to: f64, total: f64) -> f64 {
    (to / total).sqrt() - (from / total).sqrt()
}

/// At most `max_marks` positions that split the weights into parts of about equal total weight.
fn pick_marks(weights: &[f64], max_marks: usize) -> Vec<usize> {
    let mut best = Vec::new();
    let (mut too_small, mut large_enough) = (0.0, 2.0 * weights.iter().sum::<f64>());
    for _ in 0..20 {
        let step = (too_small + large_enough) / 2.0;
        let mut marks = Vec::new();
        let mut sum = 0.0;
        for (i, &weight) in weights.iter().enumerate() {
            sum += weight;
            if weight > 0.0 && sum >= step {
                marks.push(i);
                sum = 0.0;
            }
        }
        if marks.len() > max_marks {
            too_small = step;
        } else {
            large_enough = step;
            best = marks;
        }
    }
    best
}

/// Running sums of the groups while rows are added in the order of a filter column.
struct Running {
    sums: Vec<u64>,
    /// Number of groups for every sum code (the entry of code 0 is never read).
    groups_with: Vec<i32>,
    max_code: u32,
    /// Groups with a sum above 0.
    groups: u32,
    /// Rows added so far.
    done: usize,
}

impl Running {
    fn advance(&mut self, end: usize, order: &[u32], index: &[u32], values: &[u32]) {
        while self.done < end {
            let row = order[self.done] as usize;
            let total = &mut self.sums[index[row] as usize];
            self.groups += (*total == 0 && values[row] > 0) as u32;
            self.groups_with[sum_code(*total) as usize] -= 1;
            *total += values[row] as u64;
            let code = sum_code(*total);
            self.groups_with[code as usize] += 1;
            self.max_code = self.max_code.max(code);
            self.done += 1;
        }
    }

    /// Number of groups with a sum code above `code`, for every code up to `max_code`.
    fn groups_above(&self, line: &mut [u32]) {
        let mut count = 0;
        for code in (1..=self.max_code as usize).rev() {
            line[code] = count;
            count += self.groups_with[code] as u32;
        }
        line[0] = count;
    }
}

struct Builder<'a> {
    table: &'a Table<'a>,
    input: Input,
    stats: Statistics,
    /// [filter]: how many rows of `order` belong to every line; the last line has all rows.
    line_ends: [Vec<usize>; N],
    /// [filter]: rows where test queries are asked, between the lines.
    test_ends: [Vec<usize>; N],
    /// [group][sum]
    candidates: Vec<Candidates>,
}

impl<'a> Builder<'a> {
    fn new(table: &'a Table<'a>) -> Self {
        let mut stats = Statistics {
            num_rows: table.num_rows() as u32,
            max_chunks: UNIQUE_CHUNKS as u32,
            ..Default::default()
        };
        let input = Input::new(table, &mut stats);
        stats.resize();
        let mut builder = Builder {
            table,
            input,
            stats,
            line_ends: Default::default(),
            test_ends: Default::default(),
            candidates: Vec::new(),
        };
        builder.add_lines();
        builder.add_test_ends();
        builder.candidates = (0..N * N)
            .map(|i| builder.find_candidates(i / N, i % N))
            .collect();
        builder
    }

    /// The x marks that split the rows evenly in the `share` sense, and the groups of every line.
    fn add_lines(&mut self) {
        let num_rows = self.table.num_rows();
        for filter in 0..N {
            let column = self.table.columns[filter];
            let order = &self.input.order[filter];
            let mut weights = vec![0.0; num_rows]; // a mark at i keeps the rows before i
            let mut last = 0;
            for i in 1..num_rows {
                if column[order[i] as usize] != column[order[i - 1] as usize] {
                    weights[i] = share(last as f64, i as f64, num_rows as f64);
                    last = i;
                }
            }
            let mut ends = pick_marks(&weights, NUM_LINES);
            for &end in &ends {
                // Just below the smallest value that passes: a query for that value hits the mark.
                self.stats.x_marks[filter].push(column[order[end - 1] as usize] - 1);
            }
            ends.push(num_rows);
            for group in 0..N {
                let firsts = &self.input.first_rows[pair(filter, group)];
                let groups = ends
                    .iter()
                    .map(|&end| firsts.partition_point(|&row| (row as usize) < end) as u32);
                self.stats.line_groups[pair(filter, group)] = groups.collect();
            }
            self.line_ends[filter] = ends;
        }
    }

    /// Rows where the build asks test queries: some inside every line.
    fn add_test_ends(&mut self) {
        for filter in 0..N {
            let column = self.table.columns[filter];
            let order = &self.input.order[filter];
            let mut start = 0;
            for &end in &self.line_ends[filter] {
                for test in 0..TRAIN_X {
                    let mut row = start + (end - start) * (2 * test + 1) / (2 * TRAIN_X);
                    // Only the rows before this one pass, so go to the first row with its value.
                    while row > 0 && column[order[row] as usize] == column[order[row - 1] as usize]
                    {
                        row -= 1;
                    }
                    if row > 0 {
                        self.test_ends[filter].push(row);
                    }
                }
                start = end;
            }
        }
    }

    /// For one (group, sum): the number of groups above every y code on every line, which
    /// y marks are worth storing, and test queries with their true answers.
    fn find_candidates(&self, group: usize, sum: usize) -> Candidates {
        let (table, input) = (self.table, &self.input);
        let index = &input.group_index[group];
        let values = table.columns[sum];
        let num_groups = self.stats.distinct_count[group] as usize;
        let mut sums = vec![0u64; num_groups];
        for (&g, &value) in index.iter().zip(values) {
            sums[g as usize] += value as u64;
        }
        let num_codes = sum_code(*sums.iter().max().unwrap()) as usize + 1;
        let roots: Vec<f64> = (0..=num_groups).map(|i| (i as f64).sqrt()).collect();

        let mut result = Candidates::default();
        let mut above: [Vec<u32>; N] = Default::default();
        let mut code_weights = vec![0.0; num_codes]; // from the largest code down
        for filter in 0..N {
            let order = &input.order[filter];
            let column = table.columns[filter];
            let lines = &self.line_ends[filter];
            above[filter] = vec![0; lines.len() * num_codes];
            let mut running = Running {
                sums: vec![0; num_groups],
                groups_with: vec![0; num_codes],
                max_code: 0,
                groups: 0,
                done: 0,
            };
            let (mut test, mut line_start) = (0, 0);
            for (i, &end) in lines.iter().enumerate() {
                // Test queries before the end of the line; the last one lies exactly on the x mark.
                loop {
                    let tests = &self.test_ends[filter];
                    let on_line = test == tests.len() || tests[test] >= end;
                    let stop = if on_line { end } else { tests[test] };
                    test += !on_line as usize;
                    running.advance(stop, order, index, values);
                    let smallest = column[order[stop - 1] as usize]; // the smallest that passes
                    if smallest > 0 {
                        let weight = (end - line_start) as f64;
                        result.tests[filter].extend(test_queries(&running, smallest, weight));
                    }
                    if on_line {
                        break;
                    }
                }
                line_start = end;
                let line = &mut above[filter][i * num_codes..(i + 1) * num_codes];
                running.groups_above(line);
                for code in 1..=running.max_code as usize {
                    if running.groups_with[code] > 0 {
                        let drop = roots[line[code - 1] as usize] - roots[line[code] as usize];
                        code_weights[num_codes - 1 - code] += drop / roots[line[0] as usize];
                    }
                }
            }
        }

        let mut next = 0;
        for mark in pick_marks(&code_weights, MAX_MARKS) {
            result.marks.push((num_codes - 1 - mark) as u32);
            result.weights.push(code_weights[next..=mark].iter().sum());
            next = mark + 1;
        }
        for filter in 0..N {
            for line in above[filter].chunks(num_codes) {
                for &mark in &result.marks {
                    result.counts[filter].push(count_code(line[mark as usize]));
                }
            }
        }
        result
    }

    /// Chooses the chunks of every pair for `max_chunks`.
    fn add_chunks(&mut self, max_chunks: usize) {
        self.stats.max_chunks = max_chunks as u32;
        for filter in 0..N {
            for group in 0..N {
                let groups = self.stats.distinct_count[group] as f64;
                let size = self.stats.num_chunks(group);
                let firsts = &self.input.first_rows[pair(filter, group)];
                let column = self.table.columns[filter];
                self.stats.chunks[pair(filter, group)] = (0..size)
                    .map(|k| {
                        let first = firsts[position(k as f64, groups, size as f64) as usize];
                        column[self.input.order[filter][first as usize] as usize]
                    })
                    .collect();
            }
        }
    }

    /// Stores the y marks and counts of a grid with about `size` y marks per pair.
    fn fill_grid(&mut self, size: usize) {
        for group in 0..N {
            for sum in 0..N {
                let from = &self.candidates[group * N + sum];
                // Summing the group column itself is an unlikely query.
                let mut size = if group == sum { size * 7 / 20 } else { size };
                if self.stats.distinct_count[group] as usize > MANY_GROUPS {
                    size = size * 7 / 10;
                }
                let mut picked = pick_marks(&from.weights, size.max(1));
                picked.reverse();
                self.stats.y_marks[group * N + sum] =
                    picked.iter().map(|&mark| from.marks[mark]).collect();
                for filter in 0..N {
                    let step = line_step(filter, group);
                    let num_lines = self.stats.line_groups[pair(filter, group)].len();
                    let mut counts = Vec::new();
                    // Start so that the last line, which has all rows, is stored.
                    for line in ((num_lines - 1) % step..num_lines).step_by(step) {
                        for &mark in &picked {
                            counts.push(from.counts[filter][line * from.marks.len() + mark]);
                        }
                    }
                    self.stats.grid[triple(filter, group, sum)] = counts;
                }
            }
        }
    }

    /// The largest number of y marks whose statistics still fit.
    fn largest_grid(&mut self, limit: usize) -> usize {
        let (mut fits, mut too_large) = (0, MAX_MARKS + 1);
        while too_large - fits > 1 {
            // A large grid is slow to try and rarely fits, so start small.
            let size = ((fits + too_large) / 2).min((2 * fits).max(16));
            self.fill_grid(size);
            if encode(&mut self.stats).len() <= limit {
                fits = size;
            } else {
                too_large = size;
            }
        }
        fits
    }

    /// For every (filter, group, sum) and for x on or between lines: the levels with the best
    /// score on the test queries.
    fn fit_windows(&mut self) {
        let mut windows = vec![[0; 2]; N * N * N * 2];
        for filter in 0..N {
            for group in 0..N {
                for sum in 0..N {
                    for on_line in [false, true] {
                        let tests = &self.candidates[group * N + sum].tests[filter];
                        windows[window_index(filter, group, sum, on_line)] =
                            self.fit_window(tests, (filter, group, sum), on_line);
                    }
                }
            }
        }
        self.stats.windows = windows;
    }

    fn fit_window(
        &self,
        tests: &[TestQuery],
        (filter, group, sum): (usize, usize, usize),
        on_line: bool,
    ) -> [u8; 2] {
        // Queries that estimate answers by the range alone are not part of the fit.
        let real = |test: &&TestQuery| test.y >= (self.stats.min[sum] as u64).max(1);
        let tests: Vec<&TestQuery> = tests
            .iter()
            .filter(real)
            .filter(|test| self.stats.on_line(filter, group, test.x) == on_line)
            .collect();
        // Use at most MAX_TESTS of them, evenly spread; each stands for the ones it replaces.
        let stride = (tests.len() as f64 / MAX_TESTS as f64).max(1.0);
        let chosen: Vec<(Range, f64, f64)> = (0..)
            .map(|k| (k as f64 * stride) as usize)
            .take_while(|&i| i < tests.len())
            .map(|i| {
                let test = tests[i];
                let query = Query {
                    filter_column: filter,
                    group_column: group,
                    sum_column: sum,
                    filter_constant: test.x,
                    having_constant: test.y,
                };
                (
                    self.stats.find_range(&query),
                    test.answer as f64,
                    test.weight * stride,
                )
            })
            .collect();

        let score = |window: [u8; 2]| -> f64 {
            let total = chosen.iter();
            total
                .map(|(range, answer, weight)| {
                    weight * contest_score(*answer, apply_window(range, window), MISS_PENALTY)
                })
                .sum()
        };
        let mut best = ([0, 0], f64::MIN);
        for below in 0..WINDOW_LEVELS {
            for above in 0..WINDOW_LEVELS {
                let value = score([below, above]);
                if value > best.1 {
                    best = ([below, above], value);
                }
            }
        }
        best.0
    }
}

/// Test queries with the groups above every y that is the sum of a group (from the largest
/// one down, about TRAIN_Y of them); x is the value just below the smallest one that passes.
fn test_queries(running: &Running, smallest: u32, line_weight: f64) -> Vec<TestQuery> {
    let mut tests = Vec::new();
    let groups = running.groups as f64;
    let step = (groups / TRAIN_Y).max(1.0);
    let mut wanted = step / 2.0;
    let mut count = 0u32;
    for code in (1..=running.max_code as usize).rev() {
        if count >= running.groups {
            break;
        }
        count += running.groups_with[code] as u32;
        if count as f64 <= wanted {
            continue;
        }
        let hits = ((count as f64 - wanted) / step).floor() + 1.0;
        wanted += hits * step;
        // Like the sample queries: x + 1 is a value of the column and y + 1 is the sum of a group.
        tests.push(TestQuery {
            x: smallest - 1,
            y: smallest_sum(code as u32) - 1,
            answer: count,
            weight: hits * step / groups * line_weight,
        });
    }
    tests
}

fn encode(statistics: &mut Statistics) -> Vec<u8> {
    let mut encoder = Encoder::new();
    statistics.transfer(&mut encoder);
    encoder.finish()
}

pub fn build_statistics(table: &Table, statistics: &mut [u8]) {
    if table.num_rows() == 0 {
        return; // all zero: no rows
    }
    let limit = statistics.len() - SAFETY_BYTES;
    let mut builder = Builder::new(table);

    // The largest grid that fits; fewer chunks if they leave no room for a useful grid.
    let mut max_chunks = UNIQUE_CHUNKS;
    loop {
        builder.add_chunks(max_chunks);
        let size = builder.largest_grid(limit);
        builder.fill_grid(size); // the last size that was tried may not be the one that fits
        if size >= MIN_MARKS || max_chunks <= 10 {
            break;
        }
        max_chunks /= 2;
    }
    builder.fit_windows();

    let bytes = encode(&mut builder.stats);
    if bytes.len() <= statistics.len() {
        statistics[..bytes.len()].copy_from_slice(&bytes);
    }
}

pub fn estimate(statistics: &[u8], query: &Query) -> (u64, u64) {
    let mut stats = Statistics::default();
    stats.transfer(&mut Decoder::new(statistics));
    if stats.num_rows == 0 {
        return (0, 0);
    }
    let (filter, group, sum) = (query.filter_column, query.group_column, query.sum_column);
    let range = stats.find_range(query);
    // Every sum passes, or the query has no real HAVING: the guaranteed range is already narrow.
    if query.having_constant < (stats.min[sum] as u64).max(1) {
        return (range.lower as u64, range.upper as u64);
    }
    let on_line = stats.on_line(filter, group, query.filter_constant);
    apply_window(
        &range,
        stats.windows[window_index(filter, group, sum, on_line)],
    )
}
