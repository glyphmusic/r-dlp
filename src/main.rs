use r_dlp::{Error, Resolver, error_code};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::Arc};
use tokio::{
    io::{self, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::{Mutex, mpsc},
    task::AbortHandle,
};

fn main() {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("r-dlp: {err} (GX-RDLP-015)");
            std::process::exit(1);
        }
    };
    if let Err(error) = rt.block_on(run()) {
        eprintln!("r-dlp: {error} ({})", error_code(&error));
        std::process::exit(1);
    }
}

#[derive(Deserialize)]
struct ServeRequest {
    #[serde(default)]
    req_id: Option<u64>,
    #[serde(default)]
    cancel: Option<u64>,
    #[serde(default)]
    id: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    max_height: Option<u64>,
}

#[derive(Serialize)]
struct WithReqId<T: Serialize> {
    #[serde(skip_serializing_if = "Option::is_none")]
    req_id: Option<u64>,
    #[serde(flatten)]
    body: T,
}

#[derive(Serialize)]
struct SurroundResponse<'a> {
    kind: &'static str,
    id: &'a str,
    channels: u32,
}

#[derive(Serialize)]
struct ErrorResponse<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    error: String,
    code: &'static str,
}

#[derive(Serialize)]
struct ReadyResponse {
    ready: bool,
    version: &'static str,
    capabilities: &'static [&'static str],
}

async fn handle_request(resolver: &Resolver, req: ServeRequest) -> String {
    let req_id = req.req_id;
    let id = req.id.as_str();
    match req.kind.as_deref() {
        None | Some("audio") => match resolver.resolve(id).await {
            Ok(audio) => serialize_line(WithReqId { req_id, body: audio }),
            Err(error) => serialize_line(WithReqId {
                req_id,
                body: ErrorResponse {
                    kind: None,
                    id: Some(id),
                    error: error.to_string(),
                    code: error_code(&error),
                },
            }),
        },
        Some("surround") => match resolver.surround_channels(id).await {
            Ok(channels) => serialize_line(WithReqId {
                req_id,
                body: SurroundResponse {
                    kind: "surround",
                    id,
                    channels,
                },
            }),
            Err(error) => serialize_line(WithReqId {
                req_id,
                body: ErrorResponse {
                    kind: Some("surround"),
                    id: Some(id),
                    error: error.to_string(),
                    code: error_code(&error),
                },
            }),
        },
        Some("surround_audio") => match resolver.resolve_surround(id).await {
            Ok(audio) => serialize_line(WithReqId { req_id, body: audio }),
            Err(error) => serialize_line(WithReqId {
                req_id,
                body: ErrorResponse {
                    kind: Some("surround_audio"),
                    id: Some(id),
                    error: error.to_string(),
                    code: error_code(&error),
                },
            }),
        },
        Some("video") => {
            let max_h = req.max_height.map(|n| n.min(2160) as u32);
            match resolver.resolve_video(id, max_h).await {
                Ok(video) => serialize_line(WithReqId { req_id, body: video }),
                Err(error) => serialize_line(WithReqId {
                    req_id,
                    body: ErrorResponse {
                        kind: Some("video"),
                        id: Some(id),
                        error: error.to_string(),
                        code: error_code(&error),
                    },
                }),
            }
        }
        Some(other) => serialize_line(WithReqId {
            req_id,
            body: ErrorResponse {
                kind: Some(other),
                id: Some(id),
                error: format!("Unsupported request kind: {other}"),
                code: "GX-RDLP-014",
            },
        }),
    }
}

fn serialize_line<T: Serialize>(value: T) -> String {
    let mut s = serde_json::to_string(&value)
        .unwrap_or_else(|_| r#"{"error":"Serialization failed","code":"GX-RDLP-015"}"#.to_string());
    s.push('\n');
    s
}

async fn run_serve(resolver: Arc<Resolver>, warmup: bool) -> Result<(), Error> {
    if warmup {
        if let Err(error) = resolver.warmup().await {
            eprintln!("r-dlp: warmup skipped: {error}");
        }
    }
    let mut stdout = io::stdout();
    let ready = serialize_line(ReadyResponse {
        ready: true,
        version: env!("CARGO_PKG_VERSION"),
        capabilities: &["audio", "video", "surround", "surround_audio", "multiplex"],
    });
    stdout.write_all(ready.as_bytes()).await?;
    stdout.flush().await?;

    let (tx, mut rx) = mpsc::channel::<String>(64);
    let writer = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            if stdout.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if stdout.flush().await.is_err() {
                break;
            }
        }
    });

    let inflight: Arc<Mutex<HashMap<u64, AbortHandle>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut input = BufReader::new(io::stdin());
    let mut line = Vec::with_capacity(256);

    loop {
        line.clear();
        let bytes = (&mut input).take(4097).read_until(b'\n', &mut line).await?;
        if bytes == 0 {
            break;
        }
        if line.len() > 4096 || !line.ends_with(b"\n") {
            return Err(Error::InvalidFrame);
        }
        let request: ServeRequest = match serde_json::from_slice(&line) {
            Ok(request) => request,
            Err(_) => {
                let err_line = serialize_line(ErrorResponse {
                    kind: None,
                    id: None,
                    error: "Invalid JSON".into(),
                    code: "GX-RDLP-001",
                });
                let _ = tx.send(err_line).await;
                continue;
            }
        };

        if let Some(cancel_id) = request.cancel {
            if let Some(handle) = inflight.lock().await.remove(&cancel_id) {
                handle.abort();
            }
            continue;
        }

        if let Some(req_id) = request.req_id {
            let resolver = Arc::clone(&resolver);
            let tx = tx.clone();
            let inflight_map = Arc::clone(&inflight);
            let handle = tokio::spawn(async move {
                let out = handle_request(&resolver, request).await;
                inflight_map.lock().await.remove(&req_id);
                let _ = tx.send(out).await;
            });
            let mut map = inflight.lock().await;
            if let Some(prev) = map.insert(req_id, handle.abort_handle()) {
                prev.abort();
            }
        } else {
            // Legacy callers without req_id expect strict request/response order.
            let out = handle_request(&resolver, request).await;
            if tx.send(out).await.is_err() {
                break;
            }
        }
    }

    // Cancel any remaining in-flight tasks on stdin EOF and flush writer.
    for (_, handle) in inflight.lock().await.drain() {
        handle.abort();
    }
    drop(tx);
    let _ = writer.await;
    Ok(())
}

async fn run() -> Result<(), Error> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args == ["--version"] {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if args.is_empty() || args == ["--help"] {
        println!(
            "r-dlp [--get-url | --verify | --surround | --video [--max-height N] [--get-url]] VIDEO\nr-dlp serve [--warmup]   # newline JSON {{\"req_id\":1,\"id\":\"VIDEO_ID\",\"kind\":\"audio|video|surround|surround_audio\",\"max_height\":720}} on stdin"
        );
        return Ok(());
    }
    let resolver = Arc::new(Resolver::new()?);
    if args == ["serve"] || args == ["serve", "--warmup"] {
        return run_serve(resolver, args.len() == 2).await;
    }
    if args.first().map(String::as_str) == Some("--video") {
        let mut get_url = false;
        let mut max_height: Option<u32> = None;
        let mut input: Option<&str> = None;
        let mut i = 1;
        while i < args.len() {
            match args[i].as_str() {
                "--get-url" => get_url = true,
                "--max-height" => {
                    i += 1;
                    let raw = args
                        .get(i)
                        .ok_or(Error::InvalidUsage("Missing value for --max-height"))?;
                    max_height = Some(
                        raw.parse::<u32>()
                            .map_err(|_| Error::InvalidUsage("Invalid --max-height"))?,
                    );
                }
                v if !v.starts_with('-') && input.is_none() => input = Some(v),
                _ => return Err(Error::InvalidUsage("Unsupported arguments; see --help")),
            }
            i += 1;
        }
        let video = resolver
            .resolve_video(input.ok_or(Error::InvalidUsage("Missing VIDEO"))?, max_height)
            .await?;
        if get_url {
            println!("{}", video.url);
        } else {
            println!("{}", serde_json::to_string(&video)?);
        }
        return Ok(());
    }
    let (flag, input) = match args.as_slice() {
        [input] => ("", input),
        [flag, input] if matches!(flag.as_str(), "--get-url" | "--verify" | "--surround") => {
            (flag.as_str(), input)
        }
        _ => return Err(Error::InvalidUsage("Unsupported arguments; see --help")),
    };
    let audio = if flag == "--surround" {
        resolver.resolve_surround(input).await?
    } else {
        resolver.resolve(input).await?
    };
    if flag == "--verify" {
        resolver.verify(&audio).await?;
    }
    if flag == "--get-url" {
        println!("{}", audio.url);
    } else {
        println!("{}", serde_json::to_string(&audio)?);
    }
    Ok(())
}
