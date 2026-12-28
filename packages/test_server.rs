//! A small site and a stand-in for Spider Cloud, for the package tests.
//!
//! The site is under any path. `POST /crawl` and `POST /scrape` answer as the API
//! does, and requests for a full URL are proxied ones.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

/// How many pages a crawl from `/` finds.
pub const PAGES: usize = 8;

pub struct Server {
  pub url: String,
  seen: Arc<Mutex<Vec<(&'static str, String)>>>,
}

impl Server {
  pub fn start() -> Self {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(vec![]));
    let log = seen.clone();
    thread::spawn(move || {
      for stream in listener.incoming().flatten() {
        let log = log.clone();
        thread::spawn(move || while answer(&stream, &log).is_some() {});
      }
    });
    Self { url, seen }
  }

  /// The paths asked for as `site`, `proxy` or `api`.
  pub fn seen(&self, kind: &str) -> Vec<String> {
    let seen = self.seen.lock().unwrap();
    seen
      .iter()
      .filter(|(k, _)| *k == kind)
      .map(|(_, path)| path.clone())
      .collect()
  }
}

fn links(path: &str) -> Vec<String> {
  match path {
    "/" => ["/about", "/blog", "/books", "/resume", "/blocked"]
      .map(String::from)
      .into(),
    "/blog" => ["/blog/1", "/blog/2"].map(String::from).into(),
    // Not linked from the start page. Enough pages to overflow a buffer.
    "/many" => (0..1500).map(|i| format!("/many/{i}")).collect(),
    _ => vec![],
  }
}

fn page(path: &str) -> String {
  let links: String = links(path)
    .iter()
    .map(|l| format!("<a href='{l}'>{l}</a>"))
    .collect();
  let text = "text ".repeat(20);
  format!(
    "<html><head><title>Page {path}</title></head><body><h1>Page {path}</h1><p>{text}</p>{links}</body></html>"
  )
}

fn path_of(url: &str) -> String {
  let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
  let path = rest.find('/').map_or("/", |at| &rest[at..]);
  path.split(['?', '#']).next().unwrap_or("/").to_string()
}

/// Answer one request. `None` when the connection is closed.
fn answer(stream: &TcpStream, seen: &Mutex<Vec<(&'static str, String)>>) -> Option<()> {
  let mut reader = BufReader::new(stream);
  let mut line = String::new();
  if reader.read_line(&mut line).ok()? == 0 {
    return None;
  }
  let target = line.split(' ').nth(1)?.to_string();
  let (post, mut length, mut key) = (line.starts_with("POST"), 0, String::new());
  loop {
    line.clear();
    reader.read_line(&mut line).ok()?;
    let Some((name, value)) = line.trim_end().split_once(": ") else {
      break;
    };
    match name.to_ascii_lowercase().as_str() {
      "content-length" => length = value.parse().ok()?,
      "authorization" => key = value.to_string(),
      _ => {}
    }
  }
  let mut body = vec![0; length];
  reader.read_exact(&mut body).ok()?;
  let (status, kind, reply) = if post {
    let body: serde_json::Value = serde_json::from_slice(&body).ok()?;
    let url = body["url"].as_str()?;
    let path = path_of(url);
    seen.lock().ok()?.push(("api", path.clone()));
    if key == "Bearer good-key" {
      let pages =
        serde_json::json!([{ "content": page(&path), "status": 200, "error": null, "url": url }]);
      ("200 OK", "application/json", pages.to_string())
    } else {
      (
        "401 Unauthorized",
        "application/json",
        r#"{"error": "bad key"}"#.to_string(),
      )
    }
  } else {
    let proxied = target.starts_with("http://");
    let path = path_of(&target);
    seen
      .lock()
      .ok()?
      .push((if proxied { "proxy" } else { "site" }, path.clone()));
    if proxied && path == "/blocked" {
      (
        "403 Forbidden",
        "text/html",
        "<html><body>denied</body></html>".to_string(),
      )
    } else {
      ("200 OK", "text/html; charset=utf-8", page(&path))
    }
  };
  let head = format!(
    "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n\r\n",
    reply.len()
  );
  let mut stream = stream;
  stream.write_all((head + &reply).as_bytes()).ok()
}
