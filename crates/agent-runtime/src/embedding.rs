//! 本地 embedding 客户端(spec D.5)。失败一律以 Err 上报,由检索层降级(D.7),
//! 绝不 panic、不静默返回零向量(那会污染检索)。

use std::future::Future;
use std::pin::Pin;

pub type Embedding = Vec<f32>;

pub trait Embedder: Send + Sync {
    fn embed<'a>(&'a self, text: &'a str)
        -> Pin<Box<dyn Future<Output = Result<Embedding, String>> + Send + 'a>>;
}

/// 对接 llama-server `--embedding` 的 HTTP 客户端。
pub struct LlamaEmbedder {
    endpoint: String, // 如 "http://127.0.0.1:8081/embedding"
    client: reqwest::Client,
}

impl LlamaEmbedder {
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self { endpoint: endpoint.into(), client: reqwest::Client::new() }
    }
}

impl Embedder for LlamaEmbedder {
    fn embed<'a>(&'a self, text: &'a str)
        -> Pin<Box<dyn Future<Output = Result<Embedding, String>> + Send + 'a>> {
        Box::pin(async move {
            let resp = self
                .client
                .post(&self.endpoint)
                .json(&serde_json::json!({ "content": text }))
                .send()
                .await
                .map_err(|e| format!("embedding request failed: {e}"))?;
            let body: serde_json::Value =
                resp.json().await.map_err(|e| format!("embedding decode failed: {e}"))?;
            let arr = body
                .get("embedding")
                .or_else(|| body.get(0).and_then(|x| x.get("embedding")))
                .and_then(|v| v.as_array())
                .ok_or("embedding field missing")?;
            Ok(arr.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect())
        })
    }
}

/// 测试用:按序返回预设向量,或恒失败。
pub struct ScriptedEmbedder {
    vectors: std::sync::Mutex<std::collections::VecDeque<Embedding>>,
    fail: bool,
}

impl ScriptedEmbedder {
    pub fn new(vectors: Vec<Embedding>) -> Self {
        Self { vectors: std::sync::Mutex::new(vectors.into()), fail: false }
    }
    pub fn failing() -> Self {
        Self { vectors: std::sync::Mutex::new(Default::default()), fail: true }
    }
}

impl Embedder for ScriptedEmbedder {
    fn embed<'a>(&'a self, _text: &'a str)
        -> Pin<Box<dyn Future<Output = Result<Embedding, String>> + Send + 'a>> {
        let fail = self.fail;
        let next = self.vectors.lock().unwrap().pop_front();
        Box::pin(async move {
            if fail { return Err("embedding server unavailable".into()); }
            next.ok_or_else(|| "no scripted embedding left".into())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scripted_embedder_returns_vector() {
        let e = ScriptedEmbedder::new(vec![vec![1.0, 0.0, 0.0]]);
        assert_eq!(e.embed("anything").await.unwrap(), vec![1.0, 0.0, 0.0]);
    }

    #[tokio::test]
    async fn embedder_error_is_propagated_for_fail_closed() {
        let e = ScriptedEmbedder::failing();
        assert!(e.embed("x").await.is_err());
    }
}
