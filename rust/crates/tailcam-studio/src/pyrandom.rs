//! Python's seeded shuffle.
//!
//! A dataset export splits samples into training and validation sets with
//! `random.Random(1234).shuffle(...)` (`src/tailcam/training/runner.py`).
//! Which sample lands in which set is part of what an export is: a model
//! trained from the same dataset by either implementation must have been
//! validated on the same frames. So this is CPython's generator, the
//! Mersenne Twister seeded the way `random.seed(int)` seeds it, and its
//! `shuffle`, which draws each index with `getrandbits` and retries.

const N: usize = 624;
const M: usize = 397;

pub struct PyRandom {
    state: [u32; N],
    index: usize,
}

impl PyRandom {
    /// `random.Random(seed)` for a seed below 2^32.
    pub fn new(seed: u32) -> Self {
        // init_genrand(19650218), then init_by_array with the one-word key.
        let mut mt = [0u32; N];
        mt[0] = 19_650_218;
        for i in 1..N {
            mt[i] =
                1_812_433_253u32.wrapping_mul(mt[i - 1] ^ (mt[i - 1] >> 30)).wrapping_add(i as u32);
        }
        let mut i = 1;
        for _ in 0..N {
            // The key has one word, so its index is always zero.
            mt[i] = (mt[i] ^ (mt[i - 1] ^ (mt[i - 1] >> 30)).wrapping_mul(1_664_525))
                .wrapping_add(seed);
            i += 1;
            if i >= N {
                mt[0] = mt[N - 1];
                i = 1;
            }
        }
        for _ in 0..N - 1 {
            mt[i] = (mt[i] ^ (mt[i - 1] ^ (mt[i - 1] >> 30)).wrapping_mul(1_566_083_941))
                .wrapping_sub(i as u32);
            i += 1;
            if i >= N {
                mt[0] = mt[N - 1];
                i = 1;
            }
        }
        mt[0] = 0x8000_0000;
        Self { state: mt, index: N }
    }

    fn next_u32(&mut self) -> u32 {
        if self.index >= N {
            let mt = &mut self.state;
            for k in 0..N {
                let y = (mt[k] & 0x8000_0000) | (mt[(k + 1) % N] & 0x7fff_ffff);
                let mag = if y & 1 == 0 { 0 } else { 0x9908_b0df };
                mt[k] = mt[(k + M) % N] ^ (y >> 1) ^ mag;
            }
            self.index = 0;
        }
        let mut y = self.state[self.index];
        self.index += 1;
        y ^= y >> 11;
        y ^= (y << 7) & 0x9d2c_5680;
        y ^= (y << 15) & 0xefc6_0000;
        y ^ (y >> 18)
    }

    /// A number below `n`, which must be between 1 and 2^32.
    fn below(&mut self, n: usize) -> usize {
        let bits = usize::BITS - n.leading_zeros();
        loop {
            let value = (self.next_u32() >> (32 - bits)) as usize;
            if value < n {
                return value;
            }
        }
    }

    /// `random.shuffle(items)`.
    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i + 1);
            items.swap(i, j);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each expected order is what Python 3.13 prints for
    /// `r = random.Random(1234); x = list(range(n)); r.shuffle(x); x`.
    #[test]
    fn shuffles_as_python_does() {
        let shuffled = |seed: u32, lengths: &[usize]| -> Vec<Vec<usize>> {
            let mut random = PyRandom::new(seed);
            lengths
                .iter()
                .map(|&n| {
                    let mut items: Vec<usize> = (0..n).collect();
                    random.shuffle(&mut items);
                    items
                })
                .collect()
        };
        assert_eq!(
            shuffled(1234, &[10]),
            [[2, 8, 3, 5, 6, 4, 9, 0, 1, 7]],
            "one list, as a detection export shuffles its samples"
        );
        // One generator across several lists, as a classification export
        // shuffles one class after another.
        assert_eq!(
            shuffled(1234, &[5, 1, 2, 7, 0, 3]),
            [
                vec![1, 2, 4, 0, 3],
                vec![0],
                vec![1, 0],
                vec![2, 3, 1, 4, 0, 6, 5],
                vec![],
                vec![1, 2, 0],
            ]
        );
        assert_eq!(shuffled(0, &[6]), [[4, 2, 1, 0, 5, 3]]);
        let big = &shuffled(1234, &[1000])[0];
        assert_eq!(big[..8], [56, 306, 558, 770, 733, 654, 957, 566]);
        assert_eq!(big[992..], [965, 932, 92, 7, 119, 451, 796, 989]);
    }
}
