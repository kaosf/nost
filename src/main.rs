use clap::Parser;
use file_diff::diff;
use inotify::{EventMask, Inotify, WatchMask};
use nostr::prelude::{Event, EventBuilder, FromSkStr, Keys};
use reqwest::{blocking::Client, Url};
use serde::Deserialize;
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
use std::{
    fs::{copy, read_to_string},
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
        env = "NOST_BACKEND_URL",
        default_value = "http://127.0.0.1:3000/events"
    )]
    backend_url: Url,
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

fn publish(client: &Client, url: &Url, event: &Event) -> Result<()> {
    let response = client.post(url.clone()).json(event).send()?;
    let status = response.status();
    if !status.is_success() && status != reqwest::StatusCode::BAD_GATEWAY {
        return Err(format!("backend returned HTTP {status}").into());
    }
    let reply: PublishResponse = response.json()?;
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

fn main() -> Result<()> {
    env_logger::init();

    let args = Args::parse();
    let config_dir = PathBuf::from(args.config);
    log::info!("Config directory: {}", config_dir.display());
    let data_dir = PathBuf::from(args.watch);
    log::info!("Watch directory: {}", data_dir.display());

    let mut inotify = Inotify::init().expect("Failed to initialize inotify");

    inotify
        .watches()
        .add(&data_dir, WatchMask::CLOSE_WRITE)
        .expect("Failed to add inotify watch");

    let mut buffer = [0u8; 4096];
    let keys = Keys::from_sk_str(read_to_string(config_dir.join("nsec.txt"))?.trim())?;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()?;
    let data_dir_content = data_dir.join("content.txt");
    let data_dir_hidden_content_current = data_dir.join(".content-current.txt");
    let data_dir_hidden_content_before = data_dir.join(".content-before.txt");
    let data_dir_hidden_content_before_str = data_dir_hidden_content_before.to_str().unwrap();
    let data_dir_hidden_content_current_str = data_dir_hidden_content_current.to_str().unwrap();
    loop {
        let events = inotify
            .read_events_blocking(&mut buffer)
            .expect("Failed to read inotify events");

        for event in events {
            if event.mask.contains(EventMask::ISDIR) {
                continue;
            }
            if let Some(event_name) = event.name {
                if event_name != "content.txt" {
                    continue;
                }
            } else {
                continue;
            }
            if !event.mask.contains(EventMask::CLOSE_WRITE) {
                continue;
            }

            copy(&data_dir_content, &data_dir_hidden_content_current)?;

            let binding = read_to_string(&data_dir_hidden_content_current).unwrap();
            let content = binding.as_str().trim();
            if content.is_empty() {
                log::info!("Empty!");
                continue;
            }
            if diff(
                data_dir_hidden_content_before_str,
                data_dir_hidden_content_current_str,
            ) {
                log::info!("Same!");
                continue;
            }
            log::info!("--content begin--\n{}\n--content end--", content);

            let event: Event = EventBuilder::new_text_note(content, &[]).to_event(&keys)?;
            log::info!("Event id: {}", event.id);

            if let Err(error) = publish(&client, &args.backend_url, &event) {
                log::error!("Publish failed for {}: {error}", event.id);
                continue;
            }
            log::info!("Published {}", event.id);

            copy(
                &data_dir_hidden_content_current,
                &data_dir_hidden_content_before,
            )?;
            log::debug!("After copy cur -> bef");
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
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        for (matching, accepted) in [(true, true), (false, true), (true, false)] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url =
                Url::parse(&format!("http://{}/events", listener.local_addr().unwrap())).unwrap();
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
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{response}",
                    response.len()
                )
                .unwrap();
            });
            let result = publish(&client, &url, &event);
            server.join().unwrap();
            assert_eq!(result.is_ok(), matching && accepted);
        }
    }
}
