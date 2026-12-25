use std::{
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use fastembed::{EmbeddingModel, TextEmbedding, TextInitOptions};

/// Must match the vector column size in migrations/0002_memory_embeddings.sql.
pub const DIMENSION: usize = 384;

/// Bounds the peak memory while long records are indexed.
const BATCH: usize = 4;

/// Longer than a usual query.
const PAD_TOKENS: usize = 32;

pub trait Embedder: Send + Sync {
    /// Stored with each vector so a model change marks old vectors as unindexed.
    fn model(&self) -> &str;
    fn embed_passages(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String>;
    fn embed_query(&self, text: &str) -> Result<Vec<f32>, String>;
}

/// intfloat/multilingual-e5-small through ONNX Runtime. Runs on the CPU and
/// handles Japanese and English text without an API key.
pub struct LocalE5 {
    model: Mutex<TextEmbedding>,
    /// Queries that wait for the model or use it.
    queries: AtomicUsize,
}

impl LocalE5 {
    /// Downloads the model files (~490 MB) on first use into `cache_dir`.
    pub fn load(cache_dir: PathBuf) -> Result<Self, String> {
        let options = TextInitOptions::new(EmbeddingModel::MultilingualE5Small)
            .with_cache_dir(cache_dir)
            .with_show_download_progress(false);
        let mut model = TextEmbedding::try_new(options).map_err(|e| e.to_string())?;
        // ONNX Runtime needs about 80 ms more when the input length differs
        // from the last one. Padding in steps keeps most queries equal.
        if let Some(padding) = model.tokenizer.get_padding_mut() {
            padding.pad_to_multiple_of = Some(PAD_TOKENS);
        }
        Ok(LocalE5 {
            model: Mutex::new(model),
            queries: AtomicUsize::new(0),
        })
    }

    fn embed(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>, String> {
        let mut model = self.model.lock().map_err(|e| e.to_string())?;
        model.embed(texts, None).map_err(|e| e.to_string())
    }
}

// E5 models expect these prefixes; without them retrieval quality drops.
impl Embedder for LocalE5 {
    fn model(&self) -> &str {
        "multilingual-e5-small"
    }

    fn embed_passages(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        let mut out = Vec::with_capacity(texts.len());
        for batch in texts.chunks(BATCH) {
            // Indexing can take minutes, so queries go first.
            while self.queries.load(Ordering::Relaxed) > 0 {
                std::thread::sleep(Duration::from_millis(5));
            }
            out.extend(self.embed(batch.iter().map(|t| format!("passage: {t}")).collect())?);
        }
        Ok(out)
    }

    fn embed_query(&self, text: &str) -> Result<Vec<f32>, String> {
        self.queries.fetch_add(1, Ordering::Relaxed);
        let result = self.embed(vec![format!("query: {text}")]);
        self.queries.fetch_sub(1, Ordering::Relaxed);
        result?
            .pop()
            .ok_or_else(|| "model returned no embedding".into())
    }
}

/// The model reads at most 512 tokens. An ASCII character costs about a third
/// of a token and a Japanese character about one, so weights of 1 and 3 keep a
/// chunk below the limit for both.
const CHUNK_WEIGHT: usize = 1_200;
const OVERLAP_WEIGHT: usize = 150;

/// Splits text into overlapping chunks, at whitespace where possible.
pub fn chunk(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.trim().chars().collect();
    let weight = |c: &char| if c.is_ascii() { 1 } else { 3 };
    let mut chunks = Vec::new();
    let mut start = 0;
    loop {
        let (mut end, mut used) = (start, 0);
        while end < chars.len() && used + weight(&chars[end]) <= CHUNK_WEIGHT {
            used += weight(&chars[end]);
            end += 1;
        }
        if end == chars.len() {
            chunks.push(chars[start..].iter().collect());
            return chunks;
        }
        // Break at whitespace only in the last quarter, so chunks stay large.
        let floor = start + (end - start) * 3 / 4;
        if let Some(i) = (floor..end).rev().find(|&i| chars[i].is_whitespace()) {
            end = i + 1;
        }
        chunks.push(chars[start..end].iter().collect());
        let (mut next, mut overlap) = (end, 0);
        while overlap < OVERLAP_WEIGHT {
            next -= 1;
            overlap += weight(&chars[next]);
        }
        start = next;
    }
}

/// pgvector text input format, bound as text and cast with `::vector`.
pub fn to_pgvector(v: &[f32]) -> String {
    let parts: Vec<String> = v.iter().map(f32::to_string).collect();
    format!("[{}]", parts.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_is_one_chunk() {
        assert_eq!(chunk(" Use bun. "), vec!["Use bun."]);
    }

    #[test]
    fn long_text_is_covered_to_the_end_with_bounded_chunks() {
        for text in ["word ".repeat(3_000), "日本語".repeat(3_000)] {
            let chunks = chunk(&text);
            assert!(chunks.len() > 1);
            assert!(text.trim().ends_with(chunks.last().unwrap().as_str()));
            for c in &chunks {
                let weight: usize = c.chars().map(|c| if c.is_ascii() { 1 } else { 3 }).sum();
                assert!(weight <= CHUNK_WEIGHT);
            }
        }
    }
}
