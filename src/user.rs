//! Statistics for `SELECT g FROM t WHERE c > x GROUP BY g HAVING SUM(s) > y`.
//!
//! 1. Heads: the rows with the largest values of every column, stored almost exactly.
//! 2. Rows:  rows with c > x, as straight segments with a bounded relative error.
//! 3. Groups: distinct g among the first r rows (ordered by c), with the measured error.
//! 4. Surfaces: for every (c, g, s) some SUM quantiles at some row counts ("lines").
//!    An estimate interpolates between lines and adds an error window calibrated during the build.
//!
//! Everything is written by an adaptive range coder. The build tries several grids that fit and
//! keeps the one with the best score on queries it generates itself.

use crate::query::Query;
use crate::table::{NUM_COLUMNS, Table};
use std::collections::HashMap;

const N: usize = NUM_COLUMNS;
/// Coordinates of sums run from 0 (largest) to UNITS (smallest).
const UNITS: u64 = 4096;
/// Bits kept of a value stored in a head.
const HEAD_BITS: u32 = 14;
/// Bits kept of a sum in the scales.
const KEY_BITS: usize = 12;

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
    sign: Chance,
}

impl Number {
    fn new() -> Self {
        Number {
            width: [Chance::NEW; 64],
            first: [Chance::NEW; 64],
            second: [[Chance::NEW; 2]; 64],
            sign: Chance::NEW,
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

    fn signed(&mut self, coder: &mut impl Coder, value: i64) -> i64 {
        let size = self.unsigned(coder, value.unsigned_abs()) as i64;
        if size != 0 && coder.bit(&mut self.sign, value < 0) {
            -size
        } else {
            size
        }
    }
}

fn bit_width(value: u64) -> usize {
    (64 - value.leading_zeros()) as usize
}

// ---------------------------------------------------------------- statistics

/// An estimate with bounds that hold for the stored data.
#[derive(Clone, Copy)]
struct Bounds {
    guess: f64,
    lower: u64,
    upper: u64,
}

impl Bounds {
    fn exact(value: u64) -> Self {
        Bounds {
            guess: value as f64,
            lower: value,
            upper: value,
        }
    }

    fn new(guess: f64, lower: u64, upper: u64) -> Self {
        let lower = lower.min(upper);
        Bounds {
            guess: guess.clamp(lower as f64, upper as f64),
            lower,
            upper,
        }
    }
}

/// Distinct groups among the first rows, at one position of `row_grid`, with the codes of the
/// largest error below and above the interpolated value on the segment before it.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct GroupPoint {
    groups: u64,
    too_high: u32,
    too_low: u32,
}

/// Prefix of the rows ordered by a filter column (largest first) and its group counts.
#[derive(Clone, Default, PartialEq, Debug)]
struct Line {
    rows: u64,
    groups: [u64; N],
}

/// A row of a head. Values of other columns are rounded down, so equal groups are recognised by
/// their labels: the distinct values of a column are numbered as they appear in the heads.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct HeadRow {
    values: [u32; N],
    labels: [u32; N],
}

#[derive(Clone, Default, PartialEq, Debug)]
struct Statistics {
    num_rows: u64,
    /// Relative error of the row counts in 1/10000.
    row_error: u64,
    num_levels: u64,
    /// Width of one sum code in coordinate units.
    code_width: u64,
    unique: [bool; N],
    has_zero: [bool; N],
    heads: [Vec<HeadRow>; N],
    /// (x, rows with c > x), x descending.
    knots: [Vec<(u32, u64)>; N],
    /// [c * N + g]
    group_points: Vec<Vec<GroupPoint>>,
    lines: [Vec<Line>; N],
    /// [g * N + s]: (sum key, coordinate), descending sums.
    scales: Vec<Vec<(u64, u64)>>,
    /// [triple][line][level]
    codes: Vec<Vec<Vec<u32>>>,
    /// [triple]: window factor codes below and above the guess.
    windows: Vec<[u32; 2]>,
}

fn triple(filter: usize, group: usize, sum: usize) -> usize {
    (filter * N + group) * N + sum
}

/// Row counts 0, 1, 2, ... growing by 25 % up to all rows.
fn row_grid(num_rows: u64) -> Vec<u64> {
    let mut grid = vec![0];
    let mut last = 0;
    while last < num_rows {
        last = (last + 1).max(last * 5 / 4).min(num_rows);
        grid.push(last);
    }
    grid
}

/// Group ranks (largest sum first) whose sums are stored; denser at the large sums.
fn level_ranks(groups: u64, num_levels: u64) -> Vec<u64> {
    if groups == 0 {
        return Vec::new();
    }
    let last = (num_levels - 1) as f64;
    let rank = |level| ((groups - 1) as f64 * (level as f64 / last).powf(1.5)).round() as u64;
    let mut ranks: Vec<u64> = (0..num_levels).map(rank).collect();
    ranks.dedup();
    ranks
}

fn error_value(code: u32) -> f64 {
    0.49 * 1.35f64.powi(code as i32)
}

fn error_code(error: f64) -> u32 {
    (0..63)
        .find(|&code| error_value(code) >= error)
        .unwrap_or(63)
}

/// Low bits of a head value that are not stored: HEAD_BITS significant ones are kept.
fn dropped_bits(value: u32) -> u32 {
    (32 - value.leading_zeros()).saturating_sub(HEAD_BITS)
}

/// Interpolation that is linear in log-log space: group counts grow like a power of the rows.
fn interpolate_power(x0: f64, y0: f64, x1: f64, y1: f64, x: f64) -> f64 {
    if y0 == y1 {
        return y0;
    }
    if x0 < 1.0 || y0 < 1.0 {
        return y0 + (y1 - y0) * ((x - x0) / (x1 - x0)).clamp(0.0, 1.0);
    }
    y0 * (y1 / y0).powf(((x / x0).ln() / (x1 / x0).ln()).clamp(0.0, 1.0))
}

/// Continues the growth of the last two points to position `k`.
fn extrapolate_groups(points: &[GroupPoint], grid: &[u64], k: usize) -> i64 {
    let last = points[k - 1].groups as f64;
    if k < 3 || points[k - 2].groups == 0 {
        return last as i64;
    }
    let before = points[k - 2].groups as f64;
    let (x0, x1, x2) = (grid[k - 2] as f64, grid[k - 1] as f64, grid[k] as f64);
    let slope = (last / before).ln() / (x1 / x0).ln();
    (last * (x2 / x1).powf(slope)).round().min(x2) as i64
}

/// Monotone number with the exponent and the KEY_BITS highest bits of a sum; small sums are exact.
fn sum_key(sum: u64) -> u64 {
    let bits = KEY_BITS;
    let drop = bit_width(sum).saturating_sub(bits) as u64;
    (drop << (bits - 1)) + (sum >> drop)
}

/// Place of a sum key in the pooled distribution, 0 = at least the largest one.
fn coordinate(scale: &[(u64, u64)], sum: f64) -> f64 {
    let i = scale.partition_point(|p| p.0 as f64 > sum);
    if i == 0 || scale.is_empty() {
        return 0.0;
    }
    if i == scale.len() {
        return scale[i - 1].1 as f64;
    }
    let ((x0, y0), (x1, y1)) = (scale[i - 1], scale[i]);
    y0 as f64 + (y1 - y0) as f64 * ((x0 as f64 - sum) / (x0 - x1) as f64)
}

impl Statistics {
    /// Writes the statistics (encoder) or fills them (decoder).
    fn transfer<C: Coder>(&mut self, c: &mut C) {
        let header = &mut Number::new();
        self.num_rows = header.unsigned(c, self.num_rows);
        self.row_error = header.unsigned(c, self.row_error);
        self.num_levels = header.unsigned(c, self.num_levels);
        self.code_width = header.unsigned(c, self.code_width);
        for column in 0..N {
            self.unique[column] = c.raw_bit(self.unique[column]);
            self.has_zero[column] = c.raw_bit(self.has_zero[column]);
        }
        self.transfer_heads(c);
        let models = &mut [Number::many(66), Number::many(66)];
        for knots in &mut self.knots {
            transfer_points(c, knots, models);
        }
        self.transfer_group_points(c);
        self.transfer_lines(c);
        self.scales.resize(N * N, Vec::new());
        let models = &mut [Number::many(66), Number::many(66)];
        for scale in &mut self.scales {
            transfer_points(c, scale, models);
        }
        self.transfer_codes(c);
    }

    /// A value of another column is the recency rank of an equal earlier value, or a new value.
    fn transfer_heads<C: Coder>(&mut self, c: &mut C) {
        let mut recent: [Vec<(u32, u32)>; N] = Default::default(); // (label, value), latest last
        let mut length = Number::new();
        let (mut steps, mut ranks) = (Number::many(N), Number::many(N));
        let (mut drops, mut values) = (Number::many(N), Number::many(N));
        for filter in 0..N {
            let rows = &mut self.heads[filter];
            let count = length.unsigned(c, rows.len() as u64) as usize;
            rows.resize(count, HeadRow::default());
            let mut previous = u32::MAX;
            for row in rows {
                for column in 0..N {
                    let value = row.values[column];
                    if column == filter {
                        previous -= steps[column].unsigned(c, (previous - value) as u64) as u32;
                        (row.values[column], row.labels[column]) = (previous, previous);
                        continue;
                    }
                    let seen = &mut recent[column];
                    let rank = seen
                        .iter()
                        .rev()
                        .position(|v| v.0 == row.labels[column])
                        .map_or(0, |r| r + 1);
                    let rank = ranks[column].unsigned(c, rank as u64) as usize;
                    let entry = if rank == 0 {
                        // The low bits cleared by `round_down` are not written.
                        let drop = drops[column].unsigned(c, dropped_bits(value) as u64) as u32;
                        (
                            seen.len() as u32,
                            (values[column].unsigned(c, (value >> drop) as u64) as u32) << drop,
                        )
                    } else {
                        seen.remove(seen.len() - rank)
                    };
                    (row.labels[column], row.values[column]) = entry;
                    seen.push(entry);
                }
            }
        }
    }

    fn transfer_group_points<C: Coder>(&mut self, c: &mut C) {
        let grid = row_grid(self.num_rows);
        self.group_points.resize(N * N, Vec::new());
        let (mut steps, mut errors) = (Number::new(), Number::many(64));
        for pair in 0..N * N {
            let points = &mut self.group_points[pair];
            if self.unique[pair % N] {
                points.clear();
                continue;
            }
            points.resize(grid.len(), GroupPoint::default());
            let mut last = GroupPoint::default();
            for k in 1..grid.len() {
                let expected = extrapolate_groups(points, &grid, k);
                let point = points[k];
                last = GroupPoint {
                    groups: (expected + steps.signed(c, point.groups as i64 - expected)) as u64,
                    too_high: errors[last.too_high as usize].unsigned(c, point.too_high as u64)
                        as u32,
                    too_low: errors[last.too_low as usize].unsigned(c, point.too_low as u64) as u32,
                };
                points[k] = last;
            }
        }
    }

    fn transfer_lines<C: Coder>(&mut self, c: &mut C) {
        let grid = row_grid(self.num_rows);
        let (mut length, mut steps, mut errors) = (Number::new(), Number::new(), Number::new());
        for filter in 0..N {
            let count = length.unsigned(c, self.lines[filter].len() as u64) as usize;
            self.lines[filter].resize(count, Line::default());
            let mut previous = 0;
            for i in 0..count {
                let mut line = self.lines[filter][i].clone();
                line.rows = previous + steps.unsigned(c, line.rows.wrapping_sub(previous));
                previous = line.rows;
                for group in 0..N {
                    let expected = self
                        .interpolate_groups(filter, group, line.rows as f64, &grid)
                        .0
                        .round() as i64;
                    let error = errors.signed(c, line.groups[group] as i64 - expected);
                    line.groups[group] = (expected + error) as u64;
                }
                self.lines[filter][i] = line;
            }
        }
    }

    /// Codes are predicted from the previous level and the next looser line.
    fn transfer_codes<C: Coder>(&mut self, c: &mut C) {
        self.codes.resize(N * N * N, Vec::new());
        self.windows.resize(N * N * N, [0; 2]);
        let (mut first, mut window) = (Number::new(), Number::new());
        let mut residuals = Number::many(100);
        for t in 0..N * N * N {
            let (filter, group) = (t / (N * N), t / N % N);
            for side in 0..2 {
                self.windows[t][side] = window.unsigned(c, self.windows[t][side] as u64) as u32;
            }
            let lines = self.lines_of(filter, group);
            self.codes[t].resize(lines.len(), Vec::new());
            let mut looser: Vec<u32> = Vec::new();
            for (i, line) in lines.iter().enumerate().rev() {
                if i == 0 && !self.heads[filter].is_empty() {
                    continue; // the head gives this line
                }
                let count = level_ranks(line.groups[group], self.num_levels).len();
                let codes = &mut self.codes[t][i];
                codes.resize(count, 0);
                let same_shape = looser.len() == count;
                let mut last_residual = 0i64;
                for j in 0..count {
                    let previous = if j > 0 { codes[j - 1] as i64 } else { 0 };
                    let expected = match (same_shape, j) {
                        (true, 0) => looser[0] as i64,
                        (true, _) => previous + looser[j] as i64 - looser[j - 1] as i64,
                        (false, 0) => looser.first().map_or(0, |&v| v as i64),
                        (false, _) => previous,
                    };
                    let expected = expected.max(previous);
                    let residual = codes[j] as i64 - expected;
                    let residual = if looser.is_empty() && j == 0 {
                        first.signed(c, residual)
                    } else {
                        // A residual is about as large as the last one and as the step of the looser line.
                        let step = if same_shape && j > 0 {
                            looser[j] - looser[j - 1]
                        } else {
                            0
                        };
                        let size = |value: u64| bit_width(value).min(4);
                        let context = size(last_residual.unsigned_abs()) * 5
                            + size(step as u64)
                            + 25 * (j == 0) as usize
                            + 50 * same_shape as usize;
                        residuals[context].signed(c, residual)
                    };
                    last_residual = residual;
                    codes[j] = (expected + residual) as u32;
                }
                looser = codes.clone();
            }
        }
    }

    /// Lines used by a pair. Grouping by the filter column is rare and simple: every 4th line.
    fn lines_of(&self, filter: usize, group: usize) -> Vec<Line> {
        let lines = &self.lines[filter];
        let last = lines.len().saturating_sub(1);
        let keep = |i: usize| filter != group || i == 0 || (last - i) % 4 == 0;
        (0..lines.len())
            .filter(|&i| keep(i))
            .map(|i| lines[i].clone())
            .collect()
    }

    /// Rows with c > x.
    fn rows(&self, filter: usize, x: u32) -> Bounds {
        let knots = &self.knots[filter];
        let i = knots.partition_point(|p| p.0 > x);
        if i == 0 {
            return Bounds::exact(knots[0].1);
        }
        if i == knots.len() {
            return Bounds::exact(self.num_rows);
        }
        let ((x0, y0), (x1, y1)) = (knots[i - 1], knots[i]);
        let guess = y0 as f64 + (y1 - y0) as f64 * ((x0 - x) as f64 / (x0 - x1) as f64);
        let error = self.row_error as f64 / 10000.0;
        let lower = (guess - 0.49).min(guess / (1.0 + error)) - 1e-6;
        let upper = (guess + 0.49).max(guess / (1.0 - error)) + 1e-6;
        Bounds::new(
            guess,
            lower.ceil() as u64,
            (upper as u64).min(self.num_rows),
        )
    }

    /// Interpolated distinct groups among the first `rows` rows, and the grid position used.
    fn interpolate_groups(
        &self,
        filter: usize,
        group: usize,
        rows: f64,
        grid: &[u64],
    ) -> (f64, usize) {
        if self.unique[group] {
            return (rows, 0);
        }
        let points = &self.group_points[filter * N + group];
        let k = grid
            .partition_point(|&r| (r as f64) < rows)
            .clamp(1, grid.len() - 1);
        let (x0, x1) = (grid[k - 1] as f64, grid[k] as f64);
        (
            interpolate_power(
                x0,
                points[k - 1].groups as f64,
                x1,
                points[k].groups as f64,
                rows,
            ),
            k,
        )
    }

    /// Distinct groups among `rows` rows.
    fn groups(&self, filter: usize, group: usize, rows: Bounds) -> Bounds {
        if self.unique[group] || rows.upper == 0 {
            return rows;
        }
        let (guess, k) =
            self.interpolate_groups(filter, group, rows.guess, &row_grid(self.num_rows));
        let point = self.group_points[filter * N + group][k];
        let lower = (guess - error_value(point.too_high) - 1e-6).ceil().max(0.0) as u64;
        let upper = (guess + error_value(point.too_low) + 1e-6) as u64;
        Bounds::new(
            guess,
            lower.max((rows.lower > 0) as u64),
            upper.min(rows.upper),
        )
    }
}

/// Points with a descending first and an ascending second number.
fn transfer_points<C: Coder, T>(
    c: &mut C,
    points: &mut Vec<(T, u64)>,
    models: &mut [Vec<Number>; 2],
) where
    T: Copy + Default + Into<u64> + TryFrom<u64>,
{
    const START: usize = 65;
    let count = models[0][START].unsigned(c, points.len() as u64) as usize;
    points.resize(count, (T::default(), 0));
    let (mut x, mut y) = (0u64, 0u64);
    let (mut x_context, mut y_context) = (START, START);
    for (i, point) in points.iter_mut().enumerate() {
        let x_step = if i == 0 {
            point.0.into()
        } else {
            x.wrapping_sub(point.0.into())
        };
        let x_step = models[0][x_context].unsigned(c, x_step);
        let y_step = models[1][y_context].unsigned(c, point.1.wrapping_sub(y));
        x = if i == 0 {
            x_step
        } else {
            x.wrapping_sub(x_step)
        };
        y = y.wrapping_add(y_step);
        (x_context, y_context) = (bit_width(x_step), bit_width(y_step));
        *point = (T::try_from(x).unwrap_or_default(), y);
    }
}

// ---------------------------------------------------------------- surface of one (c, g, s)

/// One line as a curve: share of the groups with a larger sum against the (negated) coordinate.
struct Curve {
    groups: u64,
    ranks: Vec<u64>,
    share: Vec<f64>,
    height: Vec<f64>,
    lowest: Vec<f64>,
    highest: Vec<f64>,
}

impl Curve {
    fn new(groups: u64, ranks: Vec<u64>, lowest: Vec<f64>, highest: Vec<f64>) -> Self {
        let share = ranks
            .iter()
            .map(|&r| (r as f64 + 0.5) / groups as f64)
            .collect();
        let height = lowest
            .iter()
            .zip(&highest)
            .map(|(a, b)| (a + b) / 2.0)
            .collect();
        Curve {
            groups,
            ranks,
            share,
            height,
            lowest,
            highest,
        }
    }

    /// Share of the groups above `y`, and the distance of the two levels around it.
    fn share_above(&self, y: f64) -> (f64, f64) {
        let i = self.height.partition_point(|&h| h > y);
        let one_group = 1.0 / self.groups.max(1) as f64;
        if i == 0 {
            return (0.0, one_group);
        }
        if i == self.height.len() {
            return (1.0, one_group);
        }
        let (a, b) = (self.height[i - 1], self.height[i]);
        let gap = self.share[i] - self.share[i - 1];
        (self.share[i - 1] + gap * ((a - y) / (a - b)), gap)
    }

    /// Change of the slope around `y`, as a share of the groups: large where the curve bends.
    fn bend(&self, y: f64) -> f64 {
        let i = self.height.partition_point(|&h| h > y);
        if i < 2 || i + 1 >= self.height.len() {
            return 0.0;
        }
        let drop = |k: usize| self.height[k - 1] - self.height[k];
        let slope = |k: usize| (self.share[k] - self.share[k - 1]) / drop(k).max(1.0);
        ((slope(i + 1) - slope(i - 1)).abs() * drop(i)).min(1.0)
    }

    /// Groups that are certainly above `y`.
    fn at_least(&self, y: f64) -> u64 {
        match self.lowest.partition_point(|&h| h > y + 1e-9) {
            0 => 0,
            i => self.ranks[i - 1] + 1,
        }
    }

    /// Groups that may be above `y`.
    fn at_most(&self, y: f64) -> u64 {
        let i = self.highest.partition_point(|&h| h > y - 1e-9);
        self.ranks.get(i).copied().unwrap_or(self.groups)
    }
}

/// SUMs per group of some head rows: the range left by the rounding.
fn head_sums(rows: &[HeadRow], filter: usize, group: usize, sum: usize) -> Vec<(u64, u64)> {
    let mut sums: Vec<(u32, u64, u64)> = Vec::new();
    for row in rows {
        let lowest = row.values[sum] as u64;
        let dropped = if sum == filter {
            0
        } else {
            dropped_bits(row.values[sum])
        };
        let highest = lowest + (1 << dropped) - 1;
        match sums.iter_mut().find(|s| s.0 == row.labels[group]) {
            Some(s) => (s.1, s.2) = (s.1 + lowest, s.2 + highest),
            None => sums.push((row.labels[group], lowest, highest)),
        }
    }
    sums.sort_unstable_by_key(|s| std::cmp::Reverse(s.1));
    sums.iter().map(|s| (s.1, s.2)).collect()
}

struct Surface<'a> {
    rows: Vec<u64>,
    curves: Vec<Curve>,
    scale: &'a [(u64, u64)],
}

impl<'a> Surface<'a> {
    fn new(statistics: &'a Statistics, filter: usize, group: usize, sum: usize) -> Self {
        let scale = &statistics.scales[group * N + sum];
        let lines = statistics.lines_of(filter, group);
        let width = statistics.code_width as f64;
        let head = &statistics.heads[filter];
        let codes = &statistics.codes[triple(filter, group, sum)];
        let curves = lines
            .iter()
            .zip(codes)
            .enumerate()
            .map(|(i, (line, codes))| {
                if i == 0 && !head.is_empty() {
                    let sums = head_sums(head, filter, group, sum);
                    let lowest = sums
                        .iter()
                        .map(|s| -coordinate(scale, sum_key(s.0) as f64))
                        .collect();
                    let highest = sums
                        .iter()
                        .map(|s| -coordinate(scale, sum_key(s.1) as f64))
                        .collect();
                    let count = sums.len() as u64;
                    return Curve::new(count, (0..count).collect(), lowest, highest);
                }
                let groups = line.groups[group];
                let lowest = codes
                    .iter()
                    .map(|&code| -(code as f64 + 1.0) * width)
                    .collect();
                let highest = codes.iter().map(|&code| -(code as f64) * width).collect();
                Curve::new(
                    groups,
                    level_ranks(groups, statistics.num_levels),
                    lowest,
                    highest,
                )
            });
        Surface {
            curves: curves.collect(),
            rows: lines.iter().map(|l| l.rows).collect(),
            scale,
        }
    }

    /// Groups with SUM > y, and the typical error of the guess.
    fn estimate(&self, rows: Bounds, groups: Bounds, y: u64) -> (Bounds, f64) {
        // Between the sums y and y + 1 if their keys differ, so both bounds are strict.
        let y = -coordinate(self.scale, (sum_key(y) + sum_key(y + 1)) as f64 / 2.0);
        // More rows never shrink a sum: stricter lines bound from below, looser ones from above.
        let stricter = self.rows.partition_point(|&r| r <= rows.lower);
        let looser = self.rows.partition_point(|&r| r < rows.upper);
        let mut lower = if stricter > 0 {
            self.curves[stricter - 1].at_least(y)
        } else {
            0
        };
        let mut upper = self
            .curves
            .get(looser)
            .map_or(groups.upper, |c| c.at_most(y))
            .min(groups.upper);
        if groups.upper > SAMPLED_GROUPS as u64 {
            // The sums of these lines come from a sample of the groups.
            let slack = groups.upper / 50;
            lower = lower.saturating_sub(slack);
            upper = (upper + slack).min(groups.upper);
        }

        let i = self
            .rows
            .partition_point(|&r| (r as f64) < rows.guess)
            .min(self.rows.len() - 1);
        let (below, above) = (&self.curves[i.saturating_sub(1)], &self.curves[i]);
        let weight = if i == 0 {
            1.0
        } else {
            let (r0, r1) = (self.rows[i - 1] as f64, self.rows[i] as f64);
            ((rows.guess.max(1.0) / r0).ln() / (r1 / r0).ln()).clamp(0.0, 1.0)
        };
        let ((share0, gap0), (share1, gap1)) = (below.share_above(y), above.share_above(y));
        let total = groups.guess;
        let bounds = Bounds::new((share0 + (share1 - share0) * weight) * total, lower, upper);

        // Typical error, fitted on synthetic tables; the build scales it for every triple.
        let between = (share0 - share1).abs() * total;
        let middle = if i == 0 {
            1.0
        } else {
            4.0 * weight * (1.0 - weight)
        };
        let error = 0.95
            + between * (0.02 + 0.21 * middle)
            + total * (0.045 * gap0.min(gap1) + 0.02 * gap0.max(gap1))
            + total * 0.05 * below.bend(y).max(above.bend(y))
            + 0.24 * (groups.upper - groups.lower) as f64
            + 0.04 * (bounds.upper - bounds.lower) as f64
            + 0.02 * bounds.guess;
        (bounds, error)
    }
}

/// Narrows the bounds to a window around the guess.
fn apply_window((bounds, error): (Bounds, f64), window: [u32; 2]) -> (u64, u64) {
    let factor = |code: u32| {
        if code == 0 {
            f64::INFINITY
        } else {
            4.0 * 0.8f64.powi(code as i32 - 1)
        }
    };
    let lower =
        ((bounds.guess - error * factor(window[0])).ceil().max(0.0) as u64).max(bounds.lower);
    let upper = ((bounds.guess + error * factor(window[1])) as u64).min(bounds.upper);
    if lower > upper {
        let guess = (bounds.guess.round() as u64).clamp(bounds.lower, bounds.upper);
        return (guess, guess);
    }
    (lower, upper)
}

// ---------------------------------------------------------------- build

const SAMPLED_GROUPS: usize = 8192;
const HEAD_ROWS: usize = 128;
const MAX_LINES: usize = 20;
const TRAINING_FILTERS: usize = 48;
const TRAINING_SUMS: usize = 12;
const MAX_WINDOW: u32 = 16;
/// Space kept free for the error windows, which are fitted last.
const WINDOW_BYTES: usize = 128;

/// Row errors in 1/10000; the larger ones are only for tables that do not fit otherwise.
const ROW_ERRORS: [u64; 4] = [40, 100, 400, 1000];
/// (code width, scale error): precise sums with a small grid or coarse sums with a large grid.
const PRECISIONS: [(u64, f64); 3] = [(16, 5.0), (32, 10.0), (64, 20.0)];
/// (lines, levels), largest first.
const GRIDS: [(usize, u64); 12] = [
    (20, 24),
    (20, 20),
    (18, 18),
    (16, 16),
    (14, 16),
    (14, 14),
    (12, 14),
    (12, 12),
    (10, 10),
    (8, 8),
    (5, 6),
    (2, 3),
];

struct Random(u64);

impl Random {
    /// Uniform in 0..1 (xorshift).
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// One column: rows from the largest to the smallest value, dense value ids, distinct values
/// with the number of rows that are at least as large.
struct SortedColumn {
    order: Vec<u32>,
    ids: Vec<u32>,
    values: Vec<(u32, usize)>,
}

impl SortedColumn {
    fn new(column: &[u32]) -> Self {
        let mut keys: Vec<u64> = column
            .iter()
            .zip(0u64..)
            .map(|(&v, row)| (!v as u64) << 32 | row)
            .collect();
        keys.sort_unstable();
        let order: Vec<u32> = keys.iter().map(|&key| key as u32).collect();
        let mut ids = vec![0; column.len()];
        let mut values: Vec<(u32, usize)> = Vec::new();
        for (i, &row) in order.iter().enumerate() {
            let value = column[row as usize];
            match values.last_mut() {
                Some(last) if last.0 == value => last.1 = i + 1,
                _ => values.push((value, i + 1)),
            }
            ids[row as usize] = values.len() as u32 - 1;
        }
        SortedColumn { order, ids, values }
    }

    /// Index of the first distinct value with at least `rows` rows.
    fn value_at(&self, rows: usize) -> usize {
        self.values
            .partition_point(|v| v.1 < rows)
            .min(self.values.len() - 1)
    }

    /// Smallest x that keeps exactly the rows up to value `i`.
    fn smallest_x(&self, i: usize) -> u32 {
        self.values.get(i + 1).map_or(0, |v| v.0)
    }
}

/// Fewest knots whose segments stay within the error of every point: a segment grows while
/// some slope from its start still passes all tolerance intervals.
fn fit_segments<T: Copy + Into<u64>>(
    points: &[(T, u64)],
    relative: f64,
    absolute: f64,
) -> Vec<(T, u64)> {
    let mut knots = vec![points[0]];
    let mut next = 1;
    while next < points.len() {
        let (x0, y0) = knots[knots.len() - 1];
        let (mut low, mut high) = (f64::NEG_INFINITY, f64::INFINITY);
        let mut best = (next, points[next]);
        for (i, &(x, y)) in points.iter().enumerate().skip(next) {
            let distance = (x0.into() - x.into()) as f64;
            let error = absolute.max(relative * y as f64);
            low = low.max((y as f64 - error - y0 as f64) / distance);
            high = high.min((y as f64 + error - y0 as f64) / distance);
            if low > high {
                break;
            }
            let first = ((y0 as f64 + low * distance).ceil() as u64).max(y0);
            let last = (y0 as f64 + high * distance).floor();
            if last >= first as f64 {
                best = (i, (x, y.clamp(first, last as u64)));
            }
        }
        knots.push(best.1);
        next = best.0 + 1;
    }
    knots
}

/// A training query (x, y) with its true answer.
struct Training {
    x: u32,
    y: u64,
    answer: f64,
}

/// Raw material of the surfaces of one triple.
#[derive(Default)]
struct Samples {
    /// [line]: sums in descending order; a sample when there are many groups.
    sums: Vec<Vec<u64>>,
    training: Vec<Training>,
}

struct Builder {
    columns: Vec<SortedColumn>,
    base: Statistics,
    samples: Vec<Samples>,
    pools: Vec<Vec<u64>>,
}

impl Builder {
    fn new(table: &Table) -> Self {
        let columns: Vec<SortedColumn> =
            table.columns.iter().map(|c| SortedColumn::new(c)).collect();
        let num_rows = table.num_rows();
        let mut base = Statistics {
            num_rows: num_rows as u64,
            ..Default::default()
        };
        let mut labels: [HashMap<u32, u32>; N] = Default::default();
        for (c, column) in columns.iter().enumerate() {
            base.unique[c] = column.values.len() == num_rows;
            base.has_zero[c] = column.values[column.values.len() - 1].0 == 0;
            let head = column.values.partition_point(|v| v.1 <= HEAD_ROWS);
            let head_rows = if head == 0 {
                0
            } else {
                column.values[head - 1].1
            };
            for &row in &column.order[..head_rows] {
                let mut head_row = HeadRow::default();
                for k in 0..N {
                    let value = table.columns[k][row as usize];
                    if k == c {
                        (head_row.values[k], head_row.labels[k]) = (value, value);
                        continue;
                    }
                    let next = labels[k].len() as u32;
                    let drop = dropped_bits(value);
                    head_row.values[k] = value >> drop << drop;
                    head_row.labels[k] = *labels[k].entry(value).or_insert(next);
                }
                base.heads[c].push(head_row);
            }
            base.lines[c] = line_positions(column, head_rows, num_rows);
        }
        let samples = (0..N * N * N).map(|_| Samples::default()).collect();
        let mut builder = Builder {
            columns,
            base,
            samples,
            pools: vec![Vec::new(); N * N],
        };
        for filter in 0..N {
            builder.scan(table, filter);
        }
        for pool in &mut builder.pools {
            pool.sort_unstable_by(|a, b| b.cmp(a));
        }
        builder
    }

    /// Adds the rows in filter order and samples the sums at every line and training filter.
    fn scan(&mut self, table: &Table, filter: usize) {
        let column = &self.columns[filter];
        let num_rows = column.order.len();
        let head_rows = self.base.heads[filter].len();
        let rows: Vec<[u32; N]> = column
            .order
            .iter()
            .map(|&row| std::array::from_fn(|c| table.columns[c][row as usize]))
            .collect();

        // Filters as rows and x: half of them uniform, half log-uniform in the rows kept.
        let mut random = Random(88172645463325252 + filter as u64);
        let mut filters: Vec<(usize, u32)> = Vec::new();
        for i in 0..TRAINING_FILTERS {
            let share = random.next();
            let rows = if i % 2 == 0 {
                (num_rows as f64).powf(share)
            } else {
                num_rows as f64 * share
            };
            let value = column.value_at(rows as usize);
            if column.values[value].1 > head_rows {
                filters.push((column.values[value].1, column.smallest_x(value)));
            }
        }
        filters.sort_unstable();
        filters.dedup();

        for group in 0..N {
            let ids = &self.columns[group].ids;
            let num_groups = self.columns[group].values.len();
            let mut counted = vec![false; num_groups];
            let mut sums = vec![[0u64; N]; num_groups];
            // Groups are dropped by hash whenever too many are followed, so strict lines are exact.
            let mut followed: Vec<u32> = Vec::new();
            let mut limit = u32::MAX;
            let hash = |id: u32| id.wrapping_mul(0x9E37_79B1) ^ 0x5bd1_e995;
            let mut groups = 0u64;
            let (mut next_line, mut next_filter) = (0, 0);
            let mut done = 0;
            while next_line < self.base.lines[filter].len() || next_filter < filters.len() {
                let line = self.base.lines[filter]
                    .get(next_line)
                    .map_or(num_rows, |l| l.rows as usize);
                let stop = filters.get(next_filter).map_or(num_rows, |f| f.0).min(line);
                for i in done..stop {
                    let id = ids[column.order[i] as usize];
                    let is_new = !counted[id as usize];
                    if is_new {
                        counted[id as usize] = true;
                        groups += 1;
                    }
                    if hash(id) > limit {
                        continue;
                    }
                    if is_new {
                        followed.push(id);
                        while followed.len() > 2 * SAMPLED_GROUPS {
                            limit /= 2;
                            followed.retain(|&id| hash(id) <= limit);
                        }
                    }
                    for (sum, &value) in sums[id as usize].iter_mut().zip(&rows[i]) {
                        *sum += value as u64;
                    }
                }
                done = stop;
                let is_line = next_line < self.base.lines[filter].len() && line == stop;
                if is_line {
                    self.base.lines[filter][next_line].groups[group] = groups;
                    next_line += 1;
                }
                let is_filter = next_filter < filters.len() && filters[next_filter].0 == stop;
                for sum in 0..N {
                    let samples = &mut self.samples[triple(filter, group, sum)];
                    let mut values: Vec<u64> =
                        followed.iter().map(|&id| sums[id as usize][sum]).collect();
                    if is_filter {
                        for _ in 0..TRAINING_SUMS {
                            let i = (random.next() * values.len() as f64) as usize;
                            let y = values[i]
                                .saturating_sub((random.next() < 0.5) as u64)
                                .max(1);
                            let above = values.iter().filter(|&&v| v > y).count();
                            let answer =
                                (above as f64 / values.len() as f64 * groups as f64).round();
                            samples.training.push(Training {
                                x: filters[next_filter].1,
                                y,
                                answer,
                            });
                        }
                    }
                    if is_line {
                        values.sort_unstable_by(|a, b| b.cmp(a));
                        let pooled = values.len().min(256);
                        self.pools[group * N + sum].extend(
                            (0..pooled).map(|i| sum_key(values[i * values.len() / pooled])),
                        );
                        samples.sums.push(values);
                    }
                }
                next_filter += is_filter as usize;
            }
        }
    }

    /// Heads, row counts and group counts; the surfaces are added by `add_surfaces`.
    fn counts(&self, row_error: u64) -> Statistics {
        let mut result = Statistics {
            row_error,
            ..self.base.clone()
        };
        for filter in 0..N {
            self.add_rows_and_groups(&mut result, filter);
        }
        result
    }

    /// Adds the surfaces of one grid, still without the error windows.
    fn add_surfaces(
        &self,
        counts: &Statistics,
        grid: (usize, u64),
        precision: (u64, f64),
    ) -> Statistics {
        let ((num_lines, num_levels), (code_width, scale_error)) = (grid, precision);
        let mut result = Statistics {
            num_levels,
            code_width,
            ..counts.clone()
        };
        result.scales = self
            .pools
            .iter()
            .map(|pool| pool_scale(pool, scale_error))
            .collect();
        let kept: Vec<Vec<usize>> = self
            .base
            .lines
            .iter()
            .map(|lines| thin_out(lines.len(), num_lines))
            .collect();
        for filter in 0..N {
            result.lines[filter] = kept[filter]
                .iter()
                .map(|&i| self.base.lines[filter][i].clone())
                .collect();
        }
        for t in 0..N * N * N {
            let (filter, group) = (t / (N * N), t / N % N);
            let scale = &result.scales[t % (N * N)];
            let lines = result.lines_of(filter, group);
            let mut codes: Vec<Vec<u32>> = Vec::new();
            for &i in &kept[filter] {
                if lines
                    .get(codes.len())
                    .is_none_or(|l| l.rows != self.base.lines[filter][i].rows)
                {
                    continue; // a line that this pair does not use
                }
                if i == 0 && !result.heads[filter].is_empty() {
                    codes.push(Vec::new());
                    continue;
                }
                let sums = &self.samples[t].sums[i];
                let groups = self.base.lines[filter][i].groups[group];
                let sum_at = |rank: u64| sums[(rank as usize * sums.len()) / groups as usize];
                let ranks = level_ranks(groups, num_levels);
                codes.push(
                    ranks
                        .iter()
                        .map(|&r| {
                            (coordinate(scale, sum_key(sum_at(r)) as f64) / code_width as f64)
                                as u32
                        })
                        .collect(),
                );
            }
            result.codes.push(codes);
        }
        result.windows = vec![[0; 2]; N * N * N];
        result
    }

    fn add_rows_and_groups(&self, result: &mut Statistics, filter: usize) {
        let column = &self.columns[filter];
        let head = result.heads[filter].len();
        // The count is constant between two values: keep both ends of every step.
        let mut points: Vec<(u32, u64)> = Vec::new();
        if head == 0 {
            points.push((column.values[0].0, 0));
        }
        for (i, &(value, rows)) in column.values.iter().enumerate() {
            if value == 0 || rows < head {
                continue;
            }
            points.push((value - 1, rows as u64));
            if column.smallest_x(i) < value - 1 {
                points.push((column.smallest_x(i), rows as u64));
            }
        }
        if points.is_empty() {
            points.push((0, result.num_rows));
        }
        result.knots[filter] = fit_segments(&points, result.row_error as f64 / 10000.0, 0.49);

        let grid = row_grid(result.num_rows);
        for group in 0..N {
            result.group_points.resize(N * N, Vec::new());
            if result.unique[group] {
                continue;
            }
            let ids = &self.columns[group].ids;
            let mut seen = vec![false; self.columns[group].values.len()];
            let mut counts = vec![0u32; column.order.len() + 1];
            for (i, &row) in column.order.iter().enumerate() {
                let id = ids[row as usize] as usize;
                counts[i + 1] = counts[i] + !seen[id] as u32;
                seen[id] = true;
            }
            let pair = filter * N + group;
            let point = |&rows: &u64| GroupPoint {
                groups: counts[rows as usize] as u64,
                ..Default::default()
            };
            result.group_points[pair] = grid.iter().map(point).collect();

            let mut errors = vec![(0f64, 0f64); grid.len()];
            let mut next = 0;
            for (i, &(value, rows)) in column.values.iter().enumerate() {
                if value == 0 || rows < head || rows < next {
                    continue;
                }
                next = rows + rows / 20_000; // large tables: check every 0.005 %
                // Every x between these two gives the same count and a guess between their guesses.
                let guess = |x| {
                    result.interpolate_groups(filter, group, result.rows(filter, x).guess, &grid)
                };
                let (first, last) = (guess(value - 1), guess(column.smallest_x(i)));
                let count = counts[rows] as f64;
                for error in &mut errors[first.1..=last.1] {
                    *error = (error.0.max(last.0 - count), error.1.max(count - first.0));
                }
            }
            for (point, error) in result.group_points[pair].iter_mut().zip(errors) {
                (point.too_high, point.too_low) = (error_code(error.0), error_code(error.1));
            }
        }
    }

    /// Chooses the window factors with the best score on the training queries of every triple.
    /// Returns the total score.
    fn fit_windows(&self, result: &mut Statistics) -> f64 {
        let mut total = 0.0;
        for t in 0..N * N * N {
            let (filter, group, sum) = (t / (N * N), t / N % N, t % N);
            let surface = Surface::new(result, filter, group, sum);
            let estimates: Vec<((Bounds, f64), f64)> = self.samples[t]
                .training
                .iter()
                .map(|q| {
                    let rows = result.rows(filter, q.x);
                    (
                        surface.estimate(rows, result.groups(filter, group, rows), q.y),
                        q.answer,
                    )
                })
                .collect();
            let score = |window| -> f64 {
                estimates
                    .iter()
                    .map(|&(estimate, answer)| score(answer, apply_window(estimate, window)))
                    .sum()
            };
            let mut window = [5, 5];
            let mut best = f64::MIN;
            for side in [0, 1, 0, 1] {
                let mut candidate = window;
                for code in 0..MAX_WINDOW {
                    candidate[side] = code;
                    let value = score(candidate);
                    if value > best {
                        (best, window[side]) = (value, code);
                    }
                }
            }
            result.windows[t] = window;
            total += best;
        }
        total
    }
}

/// Score of the contest for one query.
fn score(answer: f64, (lower, upper): (u64, u64)) -> f64 {
    if answer < lower as f64 || answer > upper as f64 {
        return 0.0;
    }
    1.0 + (answer + 1.0) / (answer + 1.0 + (upper - lower) as f64)
}

/// Row counts of the lines: the head, a mix of geometric and quadratic steps, all rows.
fn line_positions(column: &SortedColumn, head_rows: usize, num_rows: usize) -> Vec<Line> {
    let start = head_rows.max(1) as f64;
    let all = num_rows as f64;
    let mut rows = vec![num_rows];
    for i in 0..MAX_LINES {
        let w = i as f64 / MAX_LINES as f64;
        let geometric = start * (all / start).powf(w);
        let quadratic = start + (all - start) * w * w;
        rows.push(column.values[column.value_at((0.3 * geometric + 0.7 * quadratic) as usize)].1);
    }
    rows.sort_unstable();
    rows.dedup();
    rows.iter()
        .map(|&r| Line {
            rows: r as u64,
            groups: [0; N],
        })
        .collect()
}

/// `keep` evenly spread positions out of `count`, always with the first and the last one.
fn thin_out(count: usize, keep: usize) -> Vec<usize> {
    if count <= keep {
        return (0..count).collect();
    }
    (0..keep).map(|i| i * (count - 1) / (keep - 1)).collect()
}

/// Maps sums to their place in the pool (descending sums).
fn pool_scale(pool: &[u64], error: f64) -> Vec<(u64, u64)> {
    let Some(&largest) = pool.first() else {
        return Vec::new();
    };
    let mut points = vec![(largest + 1, 0)];
    let mut place = 0;
    for (i, &sum) in pool.iter().enumerate() {
        if pool.get(i + 1) == Some(&sum) {
            continue;
        }
        // A frequent sum is a jump, so the place stays constant until just above it.
        if points[points.len() - 1].0 > sum + 1 {
            points.push((sum + 1, place));
        }
        place = (i as u64 + 1) * UNITS / pool.len() as u64;
        points.push((sum, place));
    }
    fit_segments(&points, 0.0, error)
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
    let builder = Builder::new(table);
    for row_error in ROW_ERRORS {
        let counts = builder.counts(row_error);
        let mut best: Option<(f64, Vec<u8>)> = None;
        for precision in PRECISIONS {
            // The largest grid that fits at this precision.
            let fitting = GRIDS.iter().find_map(|&grid| {
                let mut candidate = builder.add_surfaces(&counts, grid, precision);
                (encode(&mut candidate).len() + WINDOW_BYTES <= statistics.len())
                    .then_some(candidate)
            });
            let Some(mut candidate) = fitting else {
                continue;
            };
            let score = builder.fit_windows(&mut candidate);
            let bytes = encode(&mut candidate);
            if bytes.len() <= statistics.len() && best.as_ref().is_none_or(|b| score > b.0) {
                best = Some((score, bytes));
            }
        }
        if let Some((_, bytes)) = best {
            statistics[..bytes.len()].copy_from_slice(&bytes);
            return;
        }
    }
}

pub fn estimate(statistics: &[u8], query: &Query) -> (u64, u64) {
    let mut decoded = Statistics::default();
    decoded.transfer(&mut Decoder::new(statistics));
    if decoded.num_rows == 0 {
        return (0, 0);
    }
    let (filter, group, sum) = (query.filter_column, query.group_column, query.sum_column);
    let (x, y) = (query.filter_constant, query.having_constant);
    let only_count = y == 0 && !decoded.has_zero[sum];

    let head = &decoded.heads[filter];
    if head.last().is_some_and(|row| x >= row.values[filter]) {
        let kept = head.partition_point(|row| row.values[filter] > x);
        let sums = head_sums(&head[..kept], filter, group, sum);
        let lower = sums.iter().filter(|s| only_count || s.0 > y).count() as u64;
        let upper = sums.iter().filter(|s| only_count || s.1 > y).count() as u64;
        return (lower, upper);
    }
    let rows = decoded.rows(filter, x);
    let groups = decoded.groups(filter, group, rows);
    if only_count || groups.upper == 0 {
        return (groups.lower, groups.upper);
    }
    let surface = Surface::new(&decoded, filter, group, sum);
    apply_window(
        surface.estimate(rows, groups, y),
        decoded.windows[triple(filter, group, sum)],
    )
}
