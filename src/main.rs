use clap::Parser;
use inotify::{EventMask, Inotify, WatchMask};
use nostr::prelude::{Event, EventBuilder, FromSkStr, Keys};
use serde::Deserialize;
use std::time::Duration;
use ureq::{
    http::{StatusCode, Uri},
    Agent,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
use std::{
    fs::{self, read_to_string, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    path::PathBuf,
};

/// Nostr + Post = Nost
#[derive(Parser, Debug)]
struct Args {
    /// Directory for config
    #[arg(short, long, default_value_t = String::from("./config/"))]
    config: String,
    /// Directory to watch
    #[arg(short, long, default_value_t = String::from("./data/"))]
    watch: String,
    /// Full nostr-client-backend publish endpoint
    #[arg(
        long,
        env = "NOST_BACKEND_URL", value_parser = parse_endpoint,
        default_value = "http://127.0.0.1:3000/events"
    )]
    backend_url: Uri,
}

#[derive(Deserialize)]
struct PublishResponse {
    id: String,
    results: Vec<RelayResult>,
}

#[derive(Deserialize)]
struct RelayResult {
    relay: String,
    accepted: bool,
    message: String,
}

fn parse_endpoint(value: &str) -> std::result::Result<Uri, String> {
    let uri: Uri = value.parse().map_err(|_| "invalid URL")?;
    if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.host().is_none() {
        return Err("expected an absolute HTTP or HTTPS URL".into());
    }
    Ok(uri)
}

fn client(proxy: Option<ureq::Proxy>) -> Agent {
    // Keep the existing ring provider to avoid requiring CMake and AWS-LC.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    Agent::config_builder()
        .proxy(proxy)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .into()
}

fn publish(client: &Agent, url: &Uri, event: &Event) -> Result<()> {
    let mut response = client
        .post(url.clone())
        .header("Content-Type", "application/json")
        .send(serde_json::to_vec(event)?)?;
    let status = response.status();
    if !status.is_success() && status != StatusCode::BAD_GATEWAY {
        return Err(format!("backend returned HTTP {status}").into());
    }
    let reply: PublishResponse = serde_json::from_reader(
        response
            .body_mut()
            .with_config()
            .limit(1024 * 1024)
            .reader(),
    )?;
    if reply.id != event.id.to_string() {
        return Err("backend returned a different event ID".into());
    }
    for result in &reply.results {
        if !result.accepted {
            log::warn!("{}: {}", result.relay, result.message);
        }
    }
    if !status.is_success() || !reply.results.iter().any(|r| r.accepted) {
        return Err(format!("no confirmed acceptance (HTTP {status})").into());
    }
    Ok(())
}

const MAX_BYTES: u64 = 1024 * 1024;

fn read_note(path: &Path) -> io::Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    let mut text = String::new();
    file.take(MAX_BYTES + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_BYTES {
        return Err(io::Error::other("note exceeds 1 MiB"));
    }
    Ok(text)
}

fn record(path: &Path, text: &str) -> io::Result<()> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = path.with_file_name(format!(".content-{}-{stamp}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = file
        .write_all(text.as_bytes())
        .and_then(|_| file.sync_all())
        .and_then(|_| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn handle_save(dir: &Path, last: &mut String, send: impl FnOnce(&str) -> Result<()>) -> Result<()> {
    let text = read_note(&dir.join("content.txt"))?;
    let note = text.trim();
    if note.is_empty() {
        log::info!("Empty!");
        return Ok(());
    }
    if note == last.trim() {
        log::info!("Same!");
        return Ok(());
    }
    send(note)?;
    // Suppress duplicates in this process even if persistence fails.
    *last = text;
    if let Err(err) = record(&dir.join(".content-before.txt"), last) {
        log::error!("Published but could not save history: {err}");
    }
    Ok(())
}

fn main() -> Result<()> {
    env_logger::init();
    let args = Args::parse();
    let dir = PathBuf::from(args.watch);
    let keys =
        Keys::from_sk_str(read_to_string(PathBuf::from(args.config).join("nsec.txt"))?.trim())?;
    let client = client(ureq::Proxy::try_from_env());
    let mut inotify = Inotify::init()?;
    inotify.watches().add(
        &dir,
        WatchMask::ONLYDIR
            | WatchMask::CLOSE_WRITE
            | WatchMask::MOVED_TO
            | WatchMask::MOVE_SELF
            | WatchMask::DELETE_SELF,
    )?;
    let mut last = match read_note(&dir.join(".content-before.txt")) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(format!("cannot read post history: {err}").into()),
    };
    log::info!("Watching {}", dir.display());
    let mut buffer = [0u8; 4096];
    loop {
        let events = match inotify.read_events_blocking(&mut buffer) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        let mut saved = false;
        for event in events {
            if event.mask.intersects(
                EventMask::IGNORED
                    | EventMask::MOVE_SELF
                    | EventMask::DELETE_SELF
                    | EventMask::UNMOUNT,
            ) {
                return Err("watch directory lost".into());
            }
            if event.mask.contains(EventMask::Q_OVERFLOW) {
                log::warn!("Watch queue overflowed, save again to post");
            }
            saved |= !event.mask.contains(EventMask::ISDIR)
                && event.name == Some("content.txt".as_ref())
                && event
                    .mask
                    .intersects(EventMask::CLOSE_WRITE | EventMask::MOVED_TO);
        }
        if saved {
            if let Err(err) = handle_save(&dir, &mut last, |note| {
                let event = EventBuilder::new_text_note(note, &[]).to_event(&keys)?;
                publish(&client, &args.backend_url, &event)?;
                let id = event.id.to_string();
                log::info!("Published {}...{}", &id[..7], &id[id.len() - 7..]);
                Ok(())
            }) {
                log::error!("Could not post content.txt: {err}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    #[test]
    fn posts_signed_event_and_checks_acceptance() {
        let event = EventBuilder::new_text_note("test", &[])
            .to_event(&Keys::generate())
            .unwrap();
        let client = client(None);
        for (status, matching, accepted) in [
            (200, true, true),
            (200, false, true),
            (200, true, false),
            (502, true, true),
            (307, true, true),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = parse_endpoint(&format!("http://{}/events", listener.local_addr().unwrap()))
                .unwrap();
            let expected = event.clone();
            let server = std::thread::spawn(move || {
                let mut stream = BufReader::new(listener.accept().unwrap().0);
                let mut lines = stream.by_ref().lines();
                assert_eq!(lines.next().unwrap().unwrap(), "POST /events HTTP/1.1");
                let len = lines
                    .map(|line| line.unwrap())
                    .take_while(|s| !s.is_empty())
                    .find_map(|line| {
                        line.to_lowercase()
                            .strip_prefix("content-length: ")?
                            .parse::<usize>()
                            .ok()
                    })
                    .unwrap();
                let mut line = String::new();
                while stream.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                    line.clear();
                }
                let mut body = vec![0; len];
                stream.read_exact(&mut body).unwrap();
                let posted = Event::from_json(String::from_utf8(body).unwrap()).unwrap();
                posted.verify().unwrap();
                assert_eq!(posted, expected);
                let id = if matching {
                    posted.id.to_string()
                } else {
                    "0".repeat(64)
                };
                let response = format!(
                    r#"{{"id":"{id}","results":[{{"relay":"ws://mock","accepted":{accepted},"message":""}}]}}"#
                );
                write!(
                    stream.get_mut(),
                    "HTTP/1.1 {status} Mock\r\nContent-Length: {}\r\n\r\n{response}",
                    response.len()
                )
                .unwrap();
            });
            let result = publish(&client, &url, &event);
            server.join().unwrap();
            assert_eq!(result.is_ok(), status == 200 && matching && accepted);
        }
    }

    #[test]
    fn only_successful_posts_update_history() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("nost-test-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let input = dir.join("content.txt");
        let history = dir.join(".content-before.txt");
        let mut last = String::new();
        fs::write(&input, "  ")?;
        handle_save(&dir, &mut last, |_| panic!("empty"))?;
        fs::write(&input, "hello\n")?;
        assert!(handle_save(&dir, &mut last, |_| Err("offline".into())).is_err());
        assert!(!history.exists());
        handle_save(&dir, &mut last, |note| {
            assert_eq!(note, "hello");
            Ok(())
        })?;
        last = read_note(&history)?;
        fs::write(&input, " hello ")?;
        handle_save(&dir, &mut last, |_| panic!("duplicate"))?;
        fs::write(&input, [0xff])?;
        assert!(read_note(&input).is_err());
        fs::write(&input, vec![b'x'; MAX_BYTES as usize + 1])?;
        assert!(read_note(&input).is_err());
        fs::remove_file(&input)?;
        std::os::unix::fs::symlink(&history, &input)?;
        assert!(read_note(&input).is_err());
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
