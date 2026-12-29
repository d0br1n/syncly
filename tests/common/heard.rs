/// What came out of an output, and when. A machine that is too busy loses pieces of it, so it is dated by when each
/// piece arrived and not only by counting.
#[derive(Default)]
struct Heard {
    rate: f64,
    samples: Vec<f32>,
    /// How many samples there were after each block, and when it arrived.
    blocks: Vec<(usize, f64)>,
}

impl Heard {
    /// Blocks can be late, but never early. So the most prompt one within this many seconds dates the others.
    const NEAR: f64 = 0.75;

    fn add(&mut self, block: impl IntoIterator<Item = f32>, time: f64) {
        self.samples.extend(block);
        self.blocks.push((self.samples.len(), time));
    }

    fn forget(&mut self) {
        self.samples.clear();
        self.blocks.clear();
    }

    /// When the first sample would have been heard, going by each block and those near it.
    fn starts(&self) -> Vec<(f64, f64)> {
        let start = |(count, time): &(usize, f64)| time - *count as f64 / self.rate;
        let near = |time: f64| self.blocks.iter().filter(move |(_, t)| (t - time).abs() < Self::NEAR);
        self.blocks.iter().map(|(_, time)| (*time, near(*time).map(start).fold(f64::INFINITY, f64::min))).collect()
    }

    /// When each knock began, in seconds.
    fn knocks(&self) -> Vec<f64> {
        let starts = self.starts();
        let (mut knocks, mut loud, mut first) = (vec![], -1e9, 0);
        for ((count, _), (_, start)) in self.blocks.iter().zip(starts) {
            for i in first..*count {
                let time = start + i as f64 / self.rate;
                if self.samples[i].abs() > 0.1 {
                    if time - loud > 0.2 {
                        knocks.push(time);
                    }
                    loud = time;
                }
            }
            first = *count;
        }
        knocks
    }

    /// When more than 3 ms were lost at once, and how many ms.
    fn skips(&self) -> Vec<(f64, f64)> {
        let starts = self.starts();
        let step = |pair: &[(f64, f64)]| (pair[1].0, (pair[1].1 - pair[0].1) * 1000.0);
        starts.windows(2).map(step).filter(|(_, ms)| ms.abs() > 3.0).collect()
    }
}
