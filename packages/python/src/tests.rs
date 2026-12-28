//! Offline tests of the Python module, called as Python calls it.

use pyo3::exceptions::{PyRuntimeError, PyValueError, PyZeroDivisionError};
use pyo3::prelude::*;
use pyo3::types::{IntoPyDict, PyBytes, PyCFunction, PyDict, PyTuple};
use std::collections::HashSet;
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};
use test_server::{Server, PAGES};

#[path = "../../test_server.rs"]
mod test_server;

const CLOUD: [&str; 4] = [
  "SPIDER_CLOUD_API_KEY",
  "SPIDER_API_KEY",
  "SPIDER_CLOUD_API_URL",
  "SPIDER_CLOUD_PROXY_URL",
];

/// The cloud settings are read from the environment, so tests take turns.
fn start() -> (MutexGuard<'static, ()>, Server) {
  static TURN: Mutex<()> = Mutex::new(());
  static PYTHON: Once = Once::new();
  let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
  PYTHON.call_once(|| {
    use crate::spider_rs;
    pyo3::append_to_inittab!(spider_rs);
    pyo3::prepare_freethreaded_python();
  });
  for name in CLOUD {
    std::env::remove_var(name);
  }
  (turn, Server::start())
}

fn use_cloud(server: &Server, key: &str) {
  std::env::set_var("SPIDER_CLOUD_API_KEY", key);
  std::env::set_var("SPIDER_CLOUD_API_URL", &server.url);
  std::env::set_var("SPIDER_CLOUD_PROXY_URL", &server.url);
}

fn website<'py>(py: Python<'py>, url: &str) -> Bound<'py, PyAny> {
  let class = py.import("spider_rs").unwrap().getattr("Website").unwrap();
  class.call1((url,)).unwrap()
}

fn with_cloud<'py>(
  website: &Bound<'py, PyAny>,
  options: &[(&str, &str)],
) -> PyResult<Bound<'py, PyAny>> {
  let options = options.into_py_dict(website.py())?;
  website.call_method("with_spider_cloud", (), Some(&options))
}

fn len(website: &Bound<'_, PyAny>, method: &str) -> usize {
  website.call_method0(method).unwrap().len().unwrap()
}

/// A Python function that calls `f` with each page.
fn on_page<'py>(
  py: Python<'py>,
  f: impl Fn(&Bound<'_, PyAny>) -> PyResult<()> + Send + 'static,
) -> Bound<'py, PyCFunction> {
  PyCFunction::new_closure(
    py,
    None,
    None,
    move |args: &Bound<'_, PyTuple>, _: Option<&Bound<'_, PyDict>>| f(&args.get_item(0)?),
  )
  .unwrap()
}

/// A function that keeps one attribute of each page, and what it kept.
fn keep<'py, T: Send + 'static>(
  py: Python<'py>,
  read: impl Fn(&Bound<'_, PyAny>) -> PyResult<T> + Send + 'static,
) -> (Bound<'py, PyCFunction>, Arc<Mutex<Vec<T>>>) {
  let kept = Arc::new(Mutex::new(vec![]));
  let store = kept.clone();
  let f = on_page(py, move |page| {
    // Read first. `read` can release the GIL, and a reader may hold the lock.
    let value = read(page)?;
    store.lock().unwrap().push(value);
    Ok(())
  });
  (f, kept)
}

#[test]
fn a_crawl_finds_every_page() {
  let (_turn, server) = start();
  Python::with_gil(|py| {
    let website = website(py, &format!("{}/", server.url));
    website.call_method0("crawl").unwrap();
    assert_eq!(len(&website, "get_links"), PAGES);
  });
}

#[test]
fn the_crawl_shortcut_returns_pages() {
  let (_turn, server) = start();
  Python::with_gil(|py| {
    let url = server.url.clone();
    pyo3_async_runtimes::tokio::run(py, async move {
      let crawl = Python::with_gil(|py| {
        let crawl = py.import("spider_rs")?.call_method1("crawl", (url,))?;
        pyo3_async_runtimes::tokio::into_future(crawl)
      })?;
      let found = crawl.await?;
      Python::with_gil(|py| {
        assert_eq!(found.bind(py).getattr("pages")?.len()?, PAGES);
        Ok(())
      })
    })
    .unwrap();
  });
}

#[test]
fn a_callback_gets_every_page() {
  let (_turn, server) = start();
  Python::with_gil(|py| {
    // The last pages are still queued when the crawl ends, so try often.
    for _ in 0..20 {
      let (f, statuses) = keep(py, |page| page.getattr("status_code")?.extract::<u16>());
      website(py, &server.url)
        .call_method1("crawl", (f,))
        .unwrap();
      assert_eq!(*statuses.lock().unwrap(), [200; PAGES]);
    }
  });
}

#[test]
fn a_slow_callback_gets_every_page() {
  let (_turn, server) = start();
  let url = format!("{}/many", server.url);
  Python::with_gil(|py| {
    let slow = || {
      keep(py, |page| {
        page
          .py()
          .allow_threads(|| std::thread::sleep(Duration::from_millis(1)));
        page.getattr("url")?.extract::<String>()
      })
    };
    let count =
      |urls: &Mutex<Vec<String>>| urls.lock().unwrap().iter().collect::<HashSet<_>>().len();
    let wait = |urls: &Mutex<Vec<String>>| {
      let end = Instant::now() + Duration::from_secs(30);
      while urls.lock().unwrap().len() < 1501 && Instant::now() < end {
        py.allow_threads(|| std::thread::sleep(Duration::from_millis(50)));
      }
      assert_eq!(count(urls), 1501);
    };

    let (f, urls) = slow();
    website(py, &url).call_method1("crawl", (f,)).unwrap();
    assert_eq!(count(&urls), 1501);

    let (f, urls) = slow();
    let background = website(py, &url);
    background.call_method1("crawl", (f, true)).unwrap();
    wait(&urls);

    let (f, urls) = slow();
    let subscribed = website(py, &url);
    subscribed.call_method1("subscribe", (f,)).unwrap();
    subscribed.call_method0("crawl").unwrap();
    wait(&urls);
  });
}

#[test]
fn stop_ends_a_crawl_from_its_callback() {
  let (_turn, server) = start();
  let url = format!("{}/many", server.url);
  Python::with_gil(|py| {
    for method in ["crawl", "scrape"] {
      let site = website(py, &url);
      let own = site.clone().unbind();
      let calls = Arc::new(Mutex::new(0));
      let seen = calls.clone();
      let f = on_page(py, move |page| {
        let count = {
          let mut calls = seen.lock().unwrap();
          *calls += 1;
          *calls
        };
        if count == 20 {
          assert!(own
            .bind(page.py())
            .call_method0("stop")?
            .extract::<bool>()?);
        }
        Ok(())
      });
      site.call_method1(method, (f,)).unwrap();
      assert_eq!(*calls.lock().unwrap(), 20);
      assert!(len(&site, "get_links") > 0);

      // The site can be crawled again.
      let (f, urls) = keep(py, |page| page.getattr("url")?.extract::<String>());
      website(py, &url).call_method1(method, (f,)).unwrap();
      assert_eq!(urls.lock().unwrap().len(), 1501);
    }
  });
}

/// Runs in a process of its own, started by the next test.
#[test]
#[ignore]
fn one_worker_child() {
  let (_turn, _server) = start();
  let url = std::env::var("TEST_SITE").unwrap();
  Python::with_gil(|py| {
    let website = website(py, &url);
    website
      .call_method1("subscribe", (on_page(py, |_| Ok(())),))
      .unwrap();
    website.call_method0("crawl").unwrap();
    assert_eq!(len(&website, "get_links"), PAGES);
  });
}

#[test]
fn a_subscriber_does_not_block_a_small_machine() {
  let (_turn, server) = start();
  let mut child = Command::new(std::env::current_exe().unwrap())
    .args(["--ignored", "--exact", "tests::one_worker_child"])
    .env("TOKIO_WORKER_THREADS", "1")
    .env("TEST_SITE", format!("{}/", server.url))
    .spawn()
    .unwrap();
  let end = Instant::now() + Duration::from_secs(30);
  loop {
    if let Some(status) = child.try_wait().unwrap() {
      assert!(status.success());
      break;
    }
    if Instant::now() > end {
      child.kill().unwrap();
      panic!("the crawl did not end");
    }
    std::thread::sleep(Duration::from_millis(50));
  }
}

#[test]
fn an_exception_in_a_callback_is_printed() {
  let (_turn, server) = start();
  Python::with_gil(|py| {
    let sys = py.import("sys").unwrap();
    let before = sys.getattr("unraisablehook").unwrap();
    let (hook, errors) = keep(py, |error| {
      error.getattr("exc_value")?.str()?.extract::<String>()
    });
    sys.setattr("unraisablehook", hook).unwrap();
    let website = website(py, &format!("{}/", server.url));
    let fail = on_page(py, |_| {
      Err(PyZeroDivisionError::new_err("division by zero"))
    });
    let crawled = website.call_method1("crawl", (fail,));
    sys.setattr("unraisablehook", before).unwrap();
    crawled.unwrap();
    assert_eq!(*errors.lock().unwrap(), ["division by zero"; PAGES]);
    assert_eq!(len(&website, "get_links"), PAGES);
  });
}

#[test]
fn the_type_stub_matches_the_module() {
  let (_turn, _server) = start();
  Python::with_gil(|py| {
    let module = py.import("spider_rs").unwrap();
    let mut class = module.clone().into_any();
    let mut checked = 0;
    for line in include_str!("../spider_rs.pyi").lines() {
      let name = |rest: &str| rest.split(['(', ':']).next().unwrap().to_string();
      if let Some(rest) = line.strip_prefix("class ") {
        class = module.getattr(name(rest)).unwrap();
      } else if let Some(rest) = line.strip_prefix("def ") {
        module.getattr(name(rest)).unwrap();
      } else if let Some(rest) = line.strip_prefix("    def ") {
        class.getattr(name(rest)).unwrap();
      } else {
        continue;
      }
      checked += 1;
    }
    assert!(checked > 50, "{checked}");
  });
}

#[test]
fn raw_content_is_bytes() {
  let (_turn, server) = start();
  Python::with_gil(|py| {
    let (f, raw) = keep(py, |page| {
      Ok(page.getattr("raw_content")?.is_instance_of::<PyBytes>())
    });
    let class = py.import("spider_rs").unwrap().getattr("Website").unwrap();
    let website = class.call1((&server.url, true)).unwrap();
    website.call_method1("crawl", (f,)).unwrap();
    assert_eq!(*raw.lock().unwrap(), [true; PAGES]);
  });
}

#[test]
fn proxy_mode_refuses_a_browser() {
  let (_turn, server) = start();
  Python::with_gil(|py| {
    let website = website(py, &server.url);
    with_cloud(&website, &[("api_key", "k"), ("mode", "proxy")]).unwrap();
    let headless = [("headless", true)].into_py_dict(py).unwrap();
    for (method, options) in [
      ("crawl", Some(&headless)),
      ("scrape", Some(&headless)),
      ("crawl_smart", None),
      ("run_cron", None),
    ] {
      let error = website.call_method(method, (), options).unwrap_err();
      assert!(error.is_instance_of::<PyValueError>(py), "{method}");
      assert!(
        error.to_string().contains("cannot run a browser"),
        "{method}"
      );
    }
    assert!(server.seen("site").is_empty());
  });
}

#[test]
fn a_scrape_keeps_its_pages() {
  let (_turn, server) = start();
  Python::with_gil(|py| {
    let website = website(py, &server.url);
    website
      .call_method1("with_blacklist_url", (vec!["/blog"],))
      .unwrap();
    website.call_method0("scrape").unwrap();
    assert_eq!(len(&website, "get_pages"), 5);
  });
}

#[test]
fn a_key_in_the_environment_does_not_turn_the_cloud_on() {
  let (_turn, server) = start();
  use_cloud(&server, "good-key");
  Python::with_gil(|py| website(py, &server.url).call_method0("crawl").map(drop)).unwrap();
  assert_eq!(server.seen("site").len(), PAGES);
  assert!(server.seen("proxy").is_empty() && server.seen("api").is_empty());
}

#[test]
fn the_cloud_returns_markdown_and_unblocks() {
  let (_turn, server) = start();
  use_cloud(&server, "good-key");
  Python::with_gil(|py| {
    let website = website(py, &server.url);
    with_cloud(&website, &[("return_format", "markdown")]).unwrap();
    let (f, pages) = keep(py, |page| page.getattr("content")?.extract::<String>());
    website.call_method1("crawl", (f,)).unwrap();
    let pages = pages.lock().unwrap();
    assert_eq!(pages.len(), PAGES);
    assert!(pages
      .iter()
      .all(|p| p.contains("# Page /") && !p.contains("<h1>")));
  });
  assert!(server.seen("site").is_empty());
  assert_eq!(server.seen("api"), ["/blocked"]);
}

#[test]
fn api_mode_sends_every_page_to_the_api() {
  let (_turn, server) = start();
  use_cloud(&server, "good-key");
  Python::with_gil(|py| {
    let website = website(py, &server.url);
    with_cloud(&website, &[("api_key", "good-key"), ("mode", "api")]).unwrap();
    website.call_method0("crawl").unwrap();
  });
  assert!(server.seen("site").is_empty() && server.seen("proxy").is_empty());
  assert_eq!(server.seen("api").len(), PAGES);
}

#[test]
fn a_missing_key_or_bad_option_raises() {
  let (_turn, server) = start();
  Python::with_gil(|py| {
    let website = website(py, &server.url);
    for (options, message) in [
      (&[][..], "SPIDER_CLOUD_API_KEY"),
      (&[("api_key", "k"), ("mode", "fast")][..], "mode"),
    ] {
      let error = with_cloud(&website, options).unwrap_err();
      assert!(error.is_instance_of::<PyValueError>(py));
      assert!(error.to_string().contains(message), "{error}");
    }
  });
}

#[test]
fn a_refused_key_raises() {
  let (_turn, server) = start();
  use_cloud(&server, "bad-key");
  Python::with_gil(|py| {
    let website = website(py, &server.url);
    with_cloud(&website, &[("mode", "api")]).unwrap();
    let error = website.call_method0("crawl").unwrap_err();
    assert!(error.is_instance_of::<PyRuntimeError>(py));
    assert!(
      error.to_string().contains("refused the API key: bad key"),
      "{error}"
    );
    let kept: String = website
      .getattr("spider_cloud_error")
      .unwrap()
      .extract()
      .unwrap();
    assert!(kept.contains("bad key"));
  });
  assert!(server.seen("site").is_empty());
}
