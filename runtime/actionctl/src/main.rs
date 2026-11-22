//! `actionctl`: thin NDJSON client for `actiond`.
//!
//! The wire types come from `action-ipc`; this binary only parses arguments,
//! connects to the Unix socket and prints the typed result. No hardware access.

#[cfg(unix)]
use action_ipc::params::{
    Codec, HelloParams, ListParams, RecId, Resolution, StartParams, StopParams,
};
#[cfg(unix)]
use action_ipc::{Call, Id, Request, Response, API_VERSION};

fn main() {
    if let Err(e) = run() {
        eprintln!("actionctl: {e}");
        std::process::exit(1);
    }
}

#[cfg(unix)]
fn run() -> Result<(), String> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;

    let mut socket = std::env::var("TSPI_CAM_SOCK")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(action_ipc::RECORD_SOCK));
    let mut args = std::env::args().skip(1).peekable();
    while let Some(arg) = args.peek() {
        if arg == "--socket" {
            args.next();
            socket = args
                .next()
                .ok_or_else(|| "--socket needs a path".to_string())?
                .into();
        } else {
            break;
        }
    }

    let command = args.next().ok_or_else(usage)?;
    let call = match command.as_str() {
        "hello" => Call::Hello(HelloParams {
            api_version: API_VERSION,
            client: format!("actionctl/{}", env!("CARGO_PKG_VERSION")),
        }),
        "status" => Call::RecordStatus,
        "show-config" => Call::DeviceConfigGet,
        "start" => {
            let mut width = 1920u32;
            let mut height = 1080u32;
            let mut codec = Codec::H264;
            let mut bitrate = 10_000u32;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--width" => width = parse(&mut args, "--width")?,
                    "--height" => height = parse(&mut args, "--height")?,
                    "--bitrate" => bitrate = parse(&mut args, "--bitrate")?,
                    "--codec" => {
                        let value: String = parse(&mut args, "--codec")?;
                        codec = match value.as_str() {
                            "h264" => Codec::H264,
                            "h265" => Codec::H265,
                            other => return Err(format!("unknown codec {other}")),
                        };
                    }
                    other => return Err(format!("unknown start argument {other}")),
                }
            }
            Call::RecordStart(StartParams {
                encode: Resolution { width, height },
                codec,
                bitrate_kbps: bitrate,
                note: None,
            })
        }
        "stop" => {
            let reason = args.next().unwrap_or_else(|| "operator".to_string());
            Call::RecordStop(StopParams { reason })
        }
        "list" => {
            let limit = args.next().map(|s| s.parse().unwrap_or(50)).unwrap_or(50);
            Call::RecordList(ListParams {
                limit,
                before: None,
            })
        }
        "get" => {
            let id = args
                .next()
                .ok_or_else(|| "get needs a rec_id".to_string())?;
            Call::RecordGet(RecId::new(id))
        }
        other => return Err(format!("unknown command {other}\n{}", usage())),
    };

    let request = Request::new(Id::Number(1), call);
    let line = serde_json::to_string(&request).map_err(|e| format!("serialize request: {e}"))?;

    let mut stream =
        UnixStream::connect(&socket).map_err(|e| format!("connect {}: {e}", socket.display()))?;
    stream
        .write_all(line.as_bytes())
        .and_then(|_| stream.write_all(b"\n"))
        .and_then(|_| stream.flush())
        .map_err(|e| format!("send: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut response_line = String::new();
    reader
        .read_line(&mut response_line)
        .map_err(|e| format!("receive: {e}"))?;
    if response_line.is_empty() {
        return Err("daemon closed the connection".to_string());
    }
    let response: Response = serde_json::from_str(response_line.trim_end())
        .map_err(|e| format!("decode response: {e}"))?;
    if let Some(error) = response.error {
        return Err(format!("{} (code {})", error.message, error.code));
    }
    let result = response.result.unwrap_or(serde_json::Value::Null);
    println!(
        "{}",
        serde_json::to_string_pretty(&result).map_err(|e| format!("format result: {e}"))?
    );
    Ok(())
}

#[cfg(not(unix))]
fn run() -> Result<(), String> {
    Err("actionctl requires a Unix socket (run it on the board)".to_string())
}

#[cfg(unix)]
fn parse<T: std::str::FromStr>(
    args: &mut impl Iterator<Item = String>,
    flag: &str,
) -> Result<T, String> {
    let raw = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
    raw.parse()
        .map_err(|_| format!("{flag}: invalid value {raw}"))
}

#[cfg(unix)]
fn usage() -> String {
    "usage: actionctl [--socket PATH] <status|start|stop|list|get ID|show-config|hello>".to_string()
}
