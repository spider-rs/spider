#![cfg(feature = "sitemap")]

use std::sync::Arc;
use std::time::Duration;

use spider::tokio::{
    self,
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Notify,
};
use spider::website::Website;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crawl_raw_stops_when_the_root_sitemap_body_times_out() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let release_stalled_body = Arc::new(Notify::new());
    let server_release = Arc::clone(&release_stalled_body);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let release_stalled_body = Arc::clone(&server_release);
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                loop {
                    let Ok(count) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if count == 0 {
                        return;
                    }
                    request.extend_from_slice(&buffer[..count]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }

                let request = String::from_utf8_lossy(&request);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");

                if path == "/" {
                    let header = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 100000\r\nConnection: close\r\n\r\n";
                    if stream.write_all(header.as_bytes()).await.is_ok() {
                        let _ = stream.write_all(b"<html><head>").await;
                        let _ = release_stalled_body.notified().await;
                    }
                } else {
                    let (status, body) = if path.ends_with("sitemap.xml") {
                        ("404 Not Found", "not found")
                    } else {
                        ("200 OK", "<html><body>ok</body></html>")
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                }
            });
        }
    });

    let mut website = Website::new(&format!("http://{address}/docs"));
    website
        .with_respect_robots_txt(false)
        .with_default_http_read_timeout(Some(Duration::from_millis(100)));

    let result = tokio::time::timeout(Duration::from_secs(2), website.crawl_raw()).await;
    release_stalled_body.notify_one();

    assert!(
        result.is_ok(),
        "crawl_raw did not stop after the root sitemap body timed out"
    );
}
