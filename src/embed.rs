use std::{path::PathBuf, sync::Mutex};

use fastembed::{EmbeddingModel, TextEmbedding, TextInitOptions};

/// Must match the vector column size in migrations/0002_memory_embeddings.sql.
pub const DIMENSION: usize = 384;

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
}

impl LocalE5 {
    /// Downloads the model files (~120 MB) on first use into `cache_dir`.
    pub fn load(cache_dir: PathBuf) -> Result<Self, String> {
        let options = TextInitOptions::new(EmbeddingModel::MultilingualE5Small)
            .with_cache_dir(cache_dir)
            .with_show_download_progress(false);
        let model = TextEmbedding::try_new(options).map_err(|e| e.to_string())?;
        Ok(LocalE5 {
            model: Mutex::new(model),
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
        self.embed(texts.iter().map(|t| format!("passage: {t}")).collect())
    }

    fn embed_query(&self, text: &str) -> Result<Vec<f32>, String> {
        self.embed(vec![format!("query: {text}")])?
            .pop()
            .ok_or_else(|| "model returned no embedding".into())
    }
}

/// pgvector text input format, bound as text and cast with `::vector`.
pub fn to_pgvector(v: &[f32]) -> String {
    let parts: Vec<String> = v.iter().map(f32::to_string).collect();
    format!("[{}]", parts.join(","))
}
