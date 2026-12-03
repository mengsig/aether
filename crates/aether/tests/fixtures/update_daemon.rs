//! Minimal process fixture for graceful shutdown and relaunch tests.

use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args().collect();
    if args.iter().any(|arg| arg == "--help") {
        println!("--foreground");
        return Ok(());
    }
    let binary = Path::new(&args[0]).file_name().unwrap().to_str().unwrap();
    if binary == "broken-aether" {
        std::process::exit(42);
    }
    let socket = PathBuf::from(arg_value(&args, "--socket"));
    assert!(socket.is_absolute());
    assert!(args.iter().any(|arg| arg == "--foreground"));
    let version = if binary == "old-aether" {
        if env::var_os("AETHER_FIXTURE_ZERO_VERSION").is_some() {
            "0.0.0"
        } else {
            "1.2.11"
        }
    } else {
        check_relaunch(&args);
        "1.5.0"
    };
    let listener = UnixListener::bind(&socket)?;
    listener.set_nonblocking(true)?;
    serve(&listener, &socket, version)
}

fn check_relaunch(args: &[String]) {
    let cwd = env::current_dir().unwrap();
    assert_eq!(
        cwd,
        PathBuf::from(env::var_os("AETHER_FIXTURE_CWD").unwrap())
    );
    assert_eq!(
        Path::new(arg_value(args, "--workspace")),
        cwd.join("project")
    );
    assert_eq!(arg_value(args, "--max-concurrent"), "2");
    for flag in ["--detached", "--yolo", "--allow-remote"] {
        assert!(args.iter().any(|arg| arg == flag), "missing {flag}");
    }
    assert_eq!(
        env::var("AETHER_FIXTURE_MARKER").unwrap(),
        "value = preserved "
    );
    assert_eq!(env::var("AETHER_DATA_DIR").unwrap(), "original-store");
    assert_eq!(env::var("AETHER_CONFIG_DIR").unwrap(), "original-config");
}

fn arg_value<'a>(args: &'a [String], flag: &str) -> &'a str {
    &args.windows(2).find(|pair| pair[0] == flag).unwrap()[1]
}

fn serve(listener: &UnixListener, socket: &Path, version: &'static str) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut peers = Vec::new();
    while Instant::now() < deadline {
        if finished_shutdown(&mut peers)? {
            return Ok(());
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let socket = socket.to_owned();
                peers.push(std::thread::spawn(move || {
                    connection(stream, &socket, version)
                }));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error),
        }
    }
    fs::remove_file(socket)?;
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "fixture was not stopped",
    ))
}

fn finished_shutdown(
    peers: &mut Vec<std::thread::JoinHandle<io::Result<bool>>>,
) -> io::Result<bool> {
    let mut index = 0;
    while index < peers.len() {
        if !peers[index].is_finished() {
            index += 1;
            continue;
        }
        let result = peers
            .swap_remove(index)
            .join()
            .map_err(|_| io::Error::other("fixture connection panicked"))?;
        match result {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

fn connection(stream: UnixStream, socket: &Path, version: &str) -> io::Result<bool> {
    let stop_behavior = env::var("AETHER_FIXTURE_STOP_BEHAVIOR").ok();
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    while reader.read_line(&mut line)? != 0 {
        let id = number(&line, "\"req\":");
        assert!(id > 0);
        if line.contains("\"cmd\":\"hello\"") {
            let protocol = number(&line, "\"protocol_version\":");
            assert!(protocol > 0);
            if version == "1.2.11"
                && stop_behavior.as_deref() == Some("legacy_protocol")
                && protocol != 13
            {
                writeln!(
                    reader.get_mut(),
                    r#"{{"frame":"reply","id":{id},"result":{{"Err":{{"code":"incompatible","message":"client protocol is not served: this daemon speaks 12 to 13"}}}}}}"#
                )?;
                return Ok(false);
            }
            writeln!(
                reader.get_mut(),
                r#"{{"frame":"reply","id":{id},"result":{{"Ok":{{"reply":"welcome","data":{{"protocol_version":{protocol},"daemon_version":"{version}","instance_id":"fixture","schema_version":1,"pid":{}}}}}}}}}"#,
                std::process::id()
            )?;
            if stop_behavior.as_deref() == Some("disconnect_after_hello") {
                return Ok(false);
            }
        } else if line.contains("\"cmd\":\"shutdown\"") {
            if stop_behavior.as_deref() == Some("disconnect_on_shutdown") {
                fs::write(socket.with_extension("shutdown-received"), version)?;
                return Ok(false);
            }
            fs::remove_file(socket)?;
            fs::write(socket.with_extension("shutdown"), version)?;
            if stop_behavior.as_deref() == Some("unclean") {
                write_unclean_stop(socket)?;
            }
            writeln!(
                reader.get_mut(),
                r#"{{"frame":"reply","id":{id},"result":{{"Ok":{{"reply":"ok"}}}}}}"#
            )?;
            if stop_behavior.as_deref() == Some("wait_after_ack") {
                wait_for_stop_release(socket)?;
            }
            return Ok(true);
        } else {
            panic!("unexpected fixture request");
        }
        line.clear();
    }
    Ok(false)
}

fn wait_for_stop_release(socket: &Path) -> io::Result<()> {
    let release = socket.with_extension("finish-stop");
    assert!(!release.exists());
    assert!(!socket.exists());
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if release.exists() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "shutdown was not released",
    ))
}

/// The record a daemon leaves when its shutdown did not finish cleanly.
fn write_unclean_stop(socket: &Path) -> io::Result<()> {
    let pid = std::process::id();
    let name = socket.file_name().unwrap().to_str().unwrap();
    let record = format!(r#"{{"pid":{pid},"clean":false,"problems":["fixture agent survived"]}}"#);
    fs::write(
        socket.with_file_name(format!("{name}.stop.{pid}.json")),
        record,
    )
}

fn number(line: &str, key: &str) -> u32 {
    let (_, tail) = line.split_once(key).unwrap();
    let digits = tail
        .trim_start()
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap();
    digits.parse().unwrap()
}
