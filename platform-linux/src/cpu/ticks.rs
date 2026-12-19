/* src/cpu/ticks.rs
 *
 * Copyright 2026 Mission Center Developers
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU General Public License as published by
 * the Free Software Foundation, either version 3 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License
 * along with this program.  If not, see <http://www.gnu.org/licenses/>.
 *
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

const PROC_STAT_IGNORE: [usize; 3] = [0, 9, 10];
const PROC_STAT_IDLE: [usize; 2] = [4, 5];
const PROC_STAT_KERNEL: [usize; 3] = [3, 6, 7];

#[derive(Debug, Copy, Clone, Default)]
pub struct Ticks {
    used: u64,
    idle: u64,
    kernel: u64,
}

impl Ticks {
    pub fn update(&mut self, line: &str) -> (f32, f32) {
        let failure = |e| {
            log::error!("Failed to read /proc/stat: {}", e);
            0
        };
        let fields = line.split_whitespace();
        let mut new_ticks = Ticks::default();
        for (pos, field) in fields.enumerate() {
            match pos {
                x if PROC_STAT_IGNORE.contains(&x) => (),
                x if PROC_STAT_IDLE.contains(&x) => {
                    new_ticks.idle += field.trim().parse::<u64>().unwrap_or_else(failure)
                }
                x if PROC_STAT_KERNEL.contains(&x) => {
                    new_ticks.kernel += field.trim().parse::<u64>().unwrap_or_else(failure)
                }
                _ => new_ticks.used += field.trim().parse::<u64>().unwrap_or_else(failure),
            }
        }

        let used = new_ticks.used.saturating_sub(self.used);
        let kernel = new_ticks.kernel.saturating_sub(self.kernel);
        let idle = new_ticks.idle.saturating_sub(self.idle);
        *self = new_ticks;

        let total_u64 = used + kernel + idle;
        if total_u64 == 0 {
            return (0.0, 0.0);
        }

        let total = total_u64 as f32;
        let total_pct = ((used + kernel) as f32 / total * 100.0).clamp(0.0, 100.0);
        let kernel_pct = (kernel as f32 / total * 100.0).clamp(0.0, 100.0);
        (
            if total_pct.is_finite() {
                total_pct
            } else {
                0.0
            },
            if kernel_pct.is_finite() {
                kernel_pct
            } else {
                0.0
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::Ticks;

    #[test]
    fn zero_delta_does_not_produce_nan() {
        let mut ticks = Ticks::default();
        let line = "cpu  100 0 50 850 0 0 0 0 0 0";
        let (total1, kernel1) = ticks.update(line);
        assert!(total1.is_finite() && kernel1.is_finite());

        // Identical sample -> zero delta -> must be 0.0, not NaN
        let (total2, kernel2) = ticks.update(line);
        assert_eq!((total2, kernel2), (0.0, 0.0));
    }

    #[test]
    fn empty_or_malformed_line_returns_zero() {
        let mut ticks = Ticks::default();
        assert_eq!(ticks.update(""), (0.0, 0.0));
        assert_eq!(ticks.update("cpu  bad data"), (0.0, 0.0));
    }
}
