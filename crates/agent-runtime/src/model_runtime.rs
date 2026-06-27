//! 自管本地模型运行时:由 agent 亲自启动 llama.cpp 的 `llama-server`,与外部 LM Studio
//! 等隔离(设计要求"local Qwen through llama.cpp")。接口借鉴
//! `E:\claude\work\agent\llama.cpp-master/tools/server/README.md`:
//! - 启动 `-m <gguf> --host 127.0.0.1 --port <p> --jinja`;
//!   **`--jinja` 是工具调用(function calling)的必需开关**,缺了工具循环就废。
//! - 就绪以 `GET /health` 判定(模型加载完成才返回成功)。
//! 进程随 app 生命周期:`kill_on_drop` 保证退出即杀,不残留。

use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::process::{Child, Command};

/// 本地模型服务器的启动参数。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalModelConfig {
    /// `llama-server(.exe)` 可执行文件路径。
    pub server_bin: PathBuf,
    /// GGUF 模型文件路径(最低 Qwen3.6,见设计基线)。
    pub model_gguf: PathBuf,
    /// 独立端口(避开 LM Studio 默认的 1234)。
    pub port: u16,
    /// 上下文窗口;`None` = 由模型决定。
    pub ctx_size: Option<u32>,
    /// VRAM 层数:`"auto"` / `"all"` / 数字;`None` = llama-server 默认(auto)。
    pub gpu_layers: Option<String>,
    /// 额外加入子进程 `PATH` 的目录,供依赖 DLL 解析(如 CUDA 运行时 cudart/cublas,
    /// LM Studio 把它们放在独立的 vendor 目录)。
    pub extra_path_dirs: Vec<PathBuf>,
}

/// 构造 llama-server 命令行参数(纯函数,可测)。
pub fn build_args(config: &LocalModelConfig) -> Vec<String> {
    let mut args = vec![
        "-m".to_owned(),
        config.model_gguf.display().to_string(),
        "--host".to_owned(),
        "127.0.0.1".to_owned(),
        "--port".to_owned(),
        config.port.to_string(),
        // 工具调用必需(借鉴 llama.cpp server README)。
        "--jinja".to_owned(),
    ];
    if let Some(ctx) = config.ctx_size {
        args.push("-c".to_owned());
        args.push(ctx.to_string());
    }
    if let Some(layers) = &config.gpu_layers {
        args.push("-ngl".to_owned());
        args.push(layers.clone());
    }
    args
}

/// 一个由本进程拥有的本地模型服务器。Drop 即杀(`kill_on_drop`)。
pub struct LocalModelServer {
    // 持有以便 Drop 时杀掉;不直接读。
    _child: Child,
    port: u16,
}

impl LocalModelServer {
    /// 启动 `llama-server`。从其可执行文件所在目录运行,使同目录 DLL(ggml-cuda 等)可解析。
    pub fn spawn(config: &LocalModelConfig) -> Result<Self> {
        let workdir = config
            .server_bin
            .parent()
            .context("server_bin has no parent directory")?;
        // Prepend the binary dir + any extra DLL dirs (CUDA runtime vendor dir) to PATH so
        // ggml-cuda.dll can resolve cudart/cublas, which live outside the backend dir.
        let mut path = workdir.display().to_string();
        for dir in &config.extra_path_dirs {
            path.push(';');
            path.push_str(&dir.display().to_string());
        }
        if let Ok(existing) = std::env::var("PATH") {
            path.push(';');
            path.push_str(&existing);
        }
        // Defend against orphaned llama-server from a previous crashed / force-killed run:
        // `kill_on_drop` only covers a clean Drop, not a force-kill or crash, so model servers
        // would otherwise accumulate (each holds GBs of RAM/VRAM → machine stalls on launch).
        // Kill any stray instance before spawning so there is never more than one. The app owns
        // its own llama-server (design: isolated from LM Studio, which is not a llama-server).
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            let _ = std::process::Command::new("taskkill")
                .args(["/F", "/IM", "llama-server.exe", "/T"])
                .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                .output();
        }
        #[cfg(not(windows))]
        {
            let _ = std::process::Command::new("pkill").args(["-f", "llama-server"]).output();
        }

        let mut command = Command::new(&config.server_bin);
        command
            .current_dir(workdir)
            .env("PATH", path)
            .args(build_args(config))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        // No console window for the spawned llama-server (it is a console subsystem exe).
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let child = command
            .spawn()
            .with_context(|| format!("failed to spawn llama-server at {:?}", config.server_bin))?;
        Ok(Self {
            _child: child,
            port: config.port,
        })
    }

    pub fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// 轮询 `GET /health` 直到模型加载就绪或超时。
    pub async fn wait_ready(&self, timeout: Duration) -> Result<()> {
        if wait_until_ready(&self.endpoint(), timeout).await {
            Ok(())
        } else {
            bail!("llama-server not ready within {timeout:?}")
        }
    }
}

/// 轮询直到模型**真正可服务**或超时。返回是否就绪。供没有 reqwest 依赖的上层(如 Tauri app)调用。
///
/// 两阶段:`/health` 200(权重加载完)后,`/health` 可能先于推理 slot 就绪返回成功,导致紧接的
/// 补全请求收到 503 "Loading model"。因此再探一发最小补全,**200 才算就绪**,消除这个竞态。
pub async fn wait_until_ready(endpoint: &str, timeout: Duration) -> bool {
    let health = format!("{endpoint}/health");
    let completions = format!("{endpoint}/v1/chat/completions");
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("health client builds");
    let deadline = Instant::now() + timeout;
    // Phase 1: weights loaded (/health succeeds).
    loop {
        if let Ok(response) = client.get(&health).send().await
            && response.status().is_success()
        {
            break;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // Phase 2: completions actually serve (slots ready) — retry past transient 503s.
    let probe = serde_json::json!({
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 1,
        "stream": false,
    });
    loop {
        if let Ok(response) = client.post(&completions).json(&probe).send().await
            && response.status().is_success()
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> LocalModelConfig {
        LocalModelConfig {
            server_bin: PathBuf::from("/x/llama-server.exe"),
            model_gguf: PathBuf::from("/m/Qwen3.6-35B-A3B-Q4_K_M.gguf"),
            port: 18234,
            ctx_size: Some(8192),
            gpu_layers: Some("all".into()),
            extra_path_dirs: vec![],
        }
    }

    #[test]
    fn args_include_model_port_and_jinja() {
        let args = build_args(&config());
        // -m <gguf>
        let m = args.iter().position(|a| a == "-m").unwrap();
        assert!(args[m + 1].ends_with("Qwen3.6-35B-A3B-Q4_K_M.gguf"));
        // --port <p>
        let p = args.iter().position(|a| a == "--port").unwrap();
        assert_eq!(args[p + 1], "18234");
        // --jinja is mandatory for tool calls
        assert!(
            args.iter().any(|a| a == "--jinja"),
            "tool calls require --jinja"
        );
        // host bound to loopback
        let h = args.iter().position(|a| a == "--host").unwrap();
        assert_eq!(args[h + 1], "127.0.0.1");
    }

    #[test]
    fn optional_ctx_and_gpu_layers_are_omitted_when_none() {
        let mut cfg = config();
        cfg.ctx_size = None;
        cfg.gpu_layers = None;
        let args = build_args(&cfg);
        assert!(!args.iter().any(|a| a == "-c"));
        assert!(!args.iter().any(|a| a == "-ngl"));
    }
}
