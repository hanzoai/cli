//! A seeded splitmix64 generator for synthetic data.
#![allow(dead_code)]

pub struct Seed(u64);

impl Seed {
    pub fn new(seed: u64) -> Seed {
        Seed(seed)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    pub fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// `words` synthetic words drawn from a vocabulary of `vocabulary`.
pub fn sentence(seed: &mut Seed, words: usize, vocabulary: usize) -> String {
    (0..words)
        .map(|_| format!("w{}", seed.below(vocabulary)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A scratch directory removed on drop.
pub struct Scratch(pub std::path::PathBuf);

impl Scratch {
    pub fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("audit-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    pub fn write(&self, name: &str, body: &str) -> std::path::PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, body).unwrap();
        path
    }

    /// One JSON Lines file of `{"id", "text"}` rows.
    pub fn jsonl(&self, name: &str, texts: &[String]) -> std::path::PathBuf {
        let body: String = texts
            .iter()
            .enumerate()
            .map(|(i, t)| format!("{{\"id\":\"i{i}\",\"text\":{t:?}}}\n"))
            .collect();
        self.write(name, &body)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
