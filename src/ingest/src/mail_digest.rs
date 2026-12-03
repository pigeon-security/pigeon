//! BLAKE3 checkpoints for a mail stream that can resume on another alarm.

use blake3::{
    CHUNK_LEN, Hasher,
    hazmat::{ChainingValue, HasherExt, Mode, merge_subtrees_non_root, merge_subtrees_root},
};
use serde::{Deserialize, Serialize};

#[derive(Default, Deserialize, Serialize)]
pub struct MailBlake3 {
    written: u64,
    stack: Vec<ChainingValue>,
    tail: Vec<u8>,
}

impl MailBlake3 {
    pub fn update(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let count = (CHUNK_LEN - self.tail.len()).min(bytes.len());
            self.tail.extend_from_slice(&bytes[..count]);
            bytes = &bytes[count..];
            if !bytes.is_empty() {
                let mut cv = self.tail_cv();
                self.written += CHUNK_LEN as u64;
                for _ in 0..(self.written / CHUNK_LEN as u64).trailing_zeros() {
                    let left = self.stack.pop().expect("BLAKE3 left subtree");
                    cv = merge_subtrees_non_root(&left, &cv, Mode::Hash);
                }
                self.stack.push(cv);
                self.tail.clear();
            }
        }
    }

    pub fn finish(&self) -> String {
        let Some((first, remaining)) = self.stack.split_first() else {
            return blake3::hash(&self.tail).to_hex().to_string();
        };
        let mut right = self.tail_cv();
        for left in remaining.iter().rev() {
            right = merge_subtrees_non_root(left, &right, Mode::Hash);
        }
        merge_subtrees_root(first, &right, Mode::Hash)
            .to_hex()
            .to_string()
    }

    fn tail_cv(&self) -> ChainingValue {
        Hasher::new()
            .set_input_offset(self.written)
            .update(&self.tail)
            .finalize_non_root()
    }
}
