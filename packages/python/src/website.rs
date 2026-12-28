use crate::{new_page, pydict_to_json_value, NPage};
use indexmap::IndexMap;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use pyo3_async_runtimes::tokio::get_runtime;
use spider::compact_str::CompactString;
use spider::configuration::{
  SpiderCloudConfig, SpiderCloudMode, WaitForDelay, WaitForIdleNetwork, WaitForSelector,
};
use spider::tokio::sync::mpsc::UnboundedReceiver;
use spider::tokio::sync::oneshot;
use spider::tokio::task::JoinHandle;
use spider::utils::{reset, shutdown};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

/// The crawls that hold their `Website` until they end, by its address.
static RUNNING: LazyLock<Mutex<HashMap<usize, (String, Arc<AtomicBool>)>>> =
  LazyLock::new(Default::default);

/// Lets `stop` reach a crawl whose `Website` is borrowed.
struct Running {
  key: usize,
  url: String,
  stopped: Arc<AtomicBool>,
}

impl Running {
  fn new(slf: &PyRefMut<'_, Website>) -> Self {
    let running = Self {
      key: slf.as_ptr() as usize,
      url: slf.inner.get_url().inner().to_string(),
      stopped: Default::default(),
    };
    let entry = (running.url.clone(), running.stopped.clone());
    RUNNING.lock().unwrap().insert(running.key, entry);
    running
  }

  /// Stop the crawl of a borrowed `Website`. The links it found are kept.
  fn stop(website: &Bound<'_, Website>) -> bool {
    let key = website.as_ptr() as usize;
    let Some((url, stopped)) = RUNNING.lock().unwrap().get(&key).cloned() else {
      return false;
    };
    stopped.store(true, Ordering::Relaxed);
    get_runtime().spawn(async move { shutdown(&url).await });
    true
  }
}

impl Drop for Running {
  fn drop(&mut self) {
    RUNNING.lock().unwrap().remove(&self.key);
    if self.stopped.load(Ordering::Relaxed) {
      // A new crawl reads the last signal, so do not leave this one there.
      let url = std::mem::take(&mut self.url);
      get_runtime().block_on(reset(&url));
    }
  }
}

/// Call back with a page. The crawl goes on after an exception, so print it.
fn call_back(callback: &PyObject, page: NPage, with_id: bool) {
  Python::with_gil(|py| {
    let result = if with_id {
      callback.call(py, (page, 0), None)
    } else {
      callback.call(py, (page,), None)
    };
    if let Err(e) = result {
      e.write_unraisable(py, None);
    }
  });
}

/// Call back with each page of a crawl that runs elsewhere.
fn listen(
  mut pages: UnboundedReceiver<spider::page::Page>,
  raw_content: bool,
  callback: PyObject,
  with_id: bool,
) -> JoinHandle<()> {
  get_runtime().spawn(async move {
    while let Some(res) = pages.recv().await {
      call_back(&callback, new_page(&res, raw_content), with_id);
    }
  })
}

/// Run a crawl and call back with each page. Returns once the crawl is done
/// and the callback has had every page. Call it without the GIL.
async fn deliver(
  crawl: impl Future<Output = ()>,
  mut pages: UnboundedReceiver<spider::page::Page>,
  raw_content: bool,
  callback: &PyObject,
  stopped: &AtomicBool,
) {
  let (done, mut is_done) = oneshot::channel::<()>();

  spider::tokio::join!(
    async move {
      crawl.await;
      drop(done);
    },
    async {
      let mut crawling = true;
      loop {
        spider::tokio::select! {
          page = pages.recv() => match page {
            Some(_) if stopped.load(Ordering::Relaxed) => (),
            Some(res) => call_back(callback, new_page(&res, raw_content), false),
            None => break,
          },
          _ = &mut is_done, if crawling => {
            crawling = false;
            // The pages already sent can still be read.
            pages.close();
          }
        }
      }
    }
  );
}

/// Refuse to start a browser in `proxy` mode. It would not use the proxy, so
/// pages would load from this machine.
fn check_browser(website: &spider::website::Website) -> PyResult<()> {
  match website.configuration.spider_cloud.as_ref() {
    Some(c) if c.mode == SpiderCloudMode::Proxy => Err(PyValueError::new_err(
      "mode=\"proxy\" cannot run a browser. Use mode=\"smart\" or mode=\"api\", or crawl without headless.",
    )),
    _ => Ok(()),
  }
}

/// Raise when Spider Cloud refused the crawl.
fn cloud_result(website: &spider::website::Website) -> PyResult<()> {
  match website.get_spider_cloud_error() {
    Some(e) => Err(PyRuntimeError::new_err(e.to_string())),
    None => Ok(()),
  }
}

/// A website holding the inner spider::website::Website from Rust fit for python.
#[pyclass]
pub struct Website {
  /// the website from spider.
  inner: spider::website::Website,
  /// spawned subscription handles.
  subscription_handles: IndexMap<u32, JoinHandle<()>>,
  /// spawned crawl handles.
  crawl_handles: IndexMap<u32, JoinHandle<()>>,
  /// do not convert content to UT8.
  raw_content: bool,
  /// is the crawl running in the background.
  running_in_background: bool, // /// the file handle for storing data
}

#[pymethods]
impl Website {
  /// a new website.
  #[new]
  #[pyo3(signature = (url, raw_content=None))]
  pub fn new(url: String, raw_content: Option<bool>) -> Self {
    Website {
      inner: spider::website::Website::new(&url),
      subscription_handles: IndexMap::new(),
      crawl_handles: IndexMap::new(),
      raw_content: raw_content.unwrap_or_default(),
      running_in_background: false, // file_handle: None,
    }
  }

  /// Get the crawl status.
  pub fn status(&self) -> String {
    self.inner.get_status().to_string()
  }

  /// subscribe and add an event listener.
  pub fn subscribe(mut slf: PyRefMut<'_, Self>, on_page_event: PyObject) -> u32 {
    let pages = slf.inner.subscribe_unbounded();
    let handle = listen(pages, slf.raw_content, on_page_event, true);

    // always return the highest value as the next id.
    let id = match slf.subscription_handles.last() {
      Some(handle) => handle.0 + 1,
      _ => 0,
    };

    slf.subscription_handles.insert(id, handle);

    id
  }

  /// remove a subscription listener.
  #[pyo3(signature = (id=None))]
  pub fn unsubscribe(&mut self, id: Option<u32>) -> bool {
    match id {
      Some(id) => {
        let handle = self.subscription_handles.get(&id);

        match handle {
          Some(h) => {
            h.abort();
            self.subscription_handles.swap_remove_entry(&id);
            true
          }
          _ => false,
        }
      }
      // we may want to get all subs and remove them
      _ => {
        let keys = self.subscription_handles.len();
        for k in self.subscription_handles.drain(..) {
          k.1.abort();
        }
        keys > 0
      }
    }
  }

  /// stop a crawl.
  #[pyo3(signature = (id=None))]
  pub fn stop(slf: &Bound<'_, Self>, id: Option<u32>) -> bool {
    let Ok(mut slf) = slf.try_borrow_mut() else {
      return Running::stop(slf);
    };
    slf.inner.stop();

    // prevent the last background run
    if slf.running_in_background {
      let domain_name = slf.inner.get_url().inner().clone();

      let _ = pyo3_async_runtimes::tokio::future_into_py(slf.py(), async move {
        shutdown(&domain_name).await;
        Ok(())
      });

      slf.running_in_background = false;
    }

    match id {
      Some(id) => {
        let handle = slf.crawl_handles.get(&id);

        match handle {
          Some(h) => {
            h.abort();
            slf.crawl_handles.swap_remove_entry(&id);
            true
          }
          _ => false,
        }
      }
      _ => {
        let keys = slf.crawl_handles.len();
        for k in slf.crawl_handles.drain(..) {
          k.1.abort();
        }
        keys > 0
      }
    }
  }

  /// crawl a website without storing the page resources bytes directly.
  #[pyo3(signature = (on_page_event=None, background=None, headless=None))]
  pub fn crawl(
    mut slf: PyRefMut<'_, Self>,
    on_page_event: Option<PyObject>,
    background: Option<bool>,
    headless: Option<bool>,
  ) -> PyResult<()> {
    // only run in background if on_page_event is handled for streaming.
    let background = background.is_some() && background.unwrap_or_default();
    let headless = headless.is_some() && headless.unwrap_or_default();

    if headless {
      check_browser(&slf.inner)?;
    }

    let raw_content = slf.raw_content;

    if background {
      slf.running_in_background = background;
    }

    match on_page_event {
      Some(callback) => {
        if background {
          let mut website = slf.inner.clone();
          let rt = get_runtime();
          let handle = listen(website.subscribe_unbounded(), raw_content, callback, false);

          let crawl_id = match slf.crawl_handles.last() {
            Some(handle) => handle.0 + 1,
            _ => 0,
          };

          let crawl_handle = rt.spawn(async move {
            if headless {
              website.crawl().await;
            } else {
              website.crawl_raw().await;
            }
          });

          let id = match slf.subscription_handles.last() {
            Some(handle) => handle.0 + 1,
            _ => 0,
          };

          slf.crawl_handles.insert(crawl_id, crawl_handle);
          slf.subscription_handles.insert(id, handle);
        } else {
          let rx2 = slf.inner.subscribe_unbounded();

          let running = Running::new(&slf);
          let py = slf.py();
          let website = &mut slf.inner;

          let crawl = async {
            if headless {
              website.crawl().await;
            } else {
              website.crawl_raw().await;
            }
          };

          let pages = deliver(crawl, rx2, raw_content, &callback, &running.stopped);
          py.allow_threads(|| get_runtime().block_on(pages));
        }
      }
      _ => {
        if background {
          let mut website = slf.inner.clone();

          let crawl_id = match slf.crawl_handles.last() {
            Some(handle) => handle.0 + 1,
            _ => 0,
          };
          let rt = get_runtime();

          let crawl_handle = rt.spawn(async move {
            if headless {
              website.crawl().await;
            } else {
              website.crawl_raw().await;
            }
          });

          slf.crawl_handles.insert(crawl_id, crawl_handle);
        } else {
          let _running = Running::new(&slf);
          let py = slf.py();
          let website = &mut slf.inner;

          let crawl = async {
            if headless {
              website.crawl().await;
            } else {
              website.crawl_raw().await;
            }
          };

          py.allow_threads(|| get_runtime().block_on(crawl));
        }
      }
    };

    if background {
      return Ok(());
    }
    cloud_result(&slf.inner)
  }

  /// crawl a website smart mode.
  #[pyo3(signature = (on_page_event=None, background=None))]
  pub fn crawl_smart(
    mut slf: PyRefMut<'_, Self>,
    on_page_event: Option<PyObject>,
    background: Option<bool>,
  ) -> PyResult<()> {
    check_browser(&slf.inner)?;

    // only run in background if on_page_event is handled for streaming.
    let background = background.is_some() && background.unwrap_or_default();
    let raw_content = slf.raw_content;

    if background {
      slf.running_in_background = background;
    }

    match on_page_event {
      Some(callback) => {
        if background {
          let mut website = slf.inner.clone();
          let rt = get_runtime();
          let handle = listen(website.subscribe_unbounded(), raw_content, callback, false);

          let crawl_id = match slf.crawl_handles.last() {
            Some(handle) => handle.0 + 1,
            _ => 0,
          };

          let crawl_handle = rt.spawn(async move {
            website.crawl_smart().await;
          });

          let id = match slf.subscription_handles.last() {
            Some(handle) => handle.0 + 1,
            _ => 0,
          };

          slf.crawl_handles.insert(crawl_id, crawl_handle);
          slf.subscription_handles.insert(id, handle);
        } else {
          let rx2 = slf.inner.subscribe_unbounded();

          let running = Running::new(&slf);
          let py = slf.py();
          let website = &mut slf.inner;

          let crawl = async {
            website.crawl_smart().await;
          };

          let pages = deliver(crawl, rx2, raw_content, &callback, &running.stopped);
          py.allow_threads(|| get_runtime().block_on(pages));
        }
      }
      _ => {
        if background {
          let mut website = slf.inner.clone();
          let rt = get_runtime();

          let crawl_id = match slf.crawl_handles.last() {
            Some(handle) => handle.0 + 1,
            _ => 0,
          };

          let crawl_handle = rt.spawn(async move {
            website.crawl_smart().await;
          });

          slf.crawl_handles.insert(crawl_id, crawl_handle);
        } else {
          let _running = Running::new(&slf);
          let py = slf.py();
          let website = &mut slf.inner;

          let crawl = async {
            website.crawl_smart().await;
          };

          py.allow_threads(|| get_runtime().block_on(crawl));
        }
      }
    };

    if background {
      return Ok(());
    }
    cloud_result(&slf.inner)
  }

  /// scrape a website holding onto the bytes stored until the end of the crawl.
  #[pyo3(signature = (on_page_event=None, background=None, headless=None))]
  pub fn scrape(
    mut slf: PyRefMut<'_, Self>,
    on_page_event: Option<PyObject>,
    background: Option<bool>,
    headless: Option<bool>,
  ) -> PyResult<()> {
    let headless = headless.is_some() && headless.unwrap_or_default();

    if headless {
      check_browser(&slf.inner)?;
    }

    let raw_content = slf.raw_content;
    let background = background.is_some() && background.unwrap_or_default();

    if background {
      slf.running_in_background = background;
    }

    match on_page_event {
      Some(callback) => {
        if background {
          let mut website = slf.inner.clone();
          let rt = get_runtime();
          let handle = listen(website.subscribe_unbounded(), raw_content, callback, false);

          let crawl_id = match slf.crawl_handles.last() {
            Some(handle) => handle.0 + 1,
            _ => 0,
          };

          let crawl_handle = rt.spawn(async move {
            if headless {
              website.scrape().await;
            } else {
              website.scrape_raw().await;
            }
          });

          let id = match slf.subscription_handles.last() {
            Some(handle) => handle.0 + 1,
            _ => 0,
          };

          slf.crawl_handles.insert(crawl_id, crawl_handle);
          slf.subscription_handles.insert(id, handle);
        } else {
          let rx2 = slf.inner.subscribe_unbounded();

          let running = Running::new(&slf);
          let py = slf.py();
          let website = &mut slf.inner;

          let crawl = async {
            if headless {
              website.scrape().await;
            } else {
              website.scrape_raw().await;
            }
          };

          let pages = deliver(crawl, rx2, raw_content, &callback, &running.stopped);
          py.allow_threads(|| get_runtime().block_on(pages));
        }
      }
      _ => {
        if background {
          let mut website = slf.inner.clone();
          let rt = get_runtime();

          let crawl_id = match slf.crawl_handles.last() {
            Some(handle) => handle.0 + 1,
            _ => 0,
          };

          let crawl_handle = rt.spawn(async move {
            if headless {
              website.scrape().await;
            } else {
              website.scrape_raw().await;
            }
          });

          slf.crawl_handles.insert(crawl_id, crawl_handle);
        } else {
          let _running = Running::new(&slf);
          let py = slf.py();
          let website = &mut slf.inner;

          let crawl = async {
            if headless {
              website.scrape().await;
            } else {
              website.scrape_raw().await;
            }
          };

          py.allow_threads(|| get_runtime().block_on(crawl));
        }
      }
    };

    if background {
      return Ok(());
    }
    cloud_result(&slf.inner)
  }

  /// run a cron job.
  #[pyo3(signature = (on_page_event=None))]
  pub fn run_cron(mut slf: PyRefMut<'_, Self>, on_page_event: Option<PyObject>) -> PyResult<Cron> {
    check_browser(&slf.inner)?;

    let cron_handle = match on_page_event {
      Some(callback) => {
        let pages = slf.inner.subscribe_unbounded();
        Some(listen(pages, slf.raw_content, callback, false))
      }
      _ => None,
    };

    let inner = get_runtime()
      .block_on(async move {
        let runner: spider::async_job::Runner = slf.inner.run_cron().await;
        Ok::<spider::async_job::Runner, ()>(runner)
      })
      .unwrap();

    Ok(Cron { inner, cron_handle })
  }

  /// get all the links of a website
  pub fn get_links(&self) -> Vec<String> {
    let links = self
      .inner
      .get_links()
      .iter()
      .map(|x| x.as_ref().to_string())
      .collect::<Vec<String>>();
    links
  }

  /// get the size of the website in amount of pages crawled. If you ran the page in the background, this value will not update.
  #[getter]
  pub fn size(slf: PyRef<'_, Self>) -> u32 {
    slf.inner.size() as u32
  }

  /// get the configuration custom HTTP headers
  pub fn get_configuration_headers(&self) -> Vec<(String, String)> {
    let mut map = Vec::new();

    if let Some(h) = self.inner.configuration.headers.as_ref() {
      for v in h.inner().iter() {
        let mut value = String::new();

        if let Ok(vv) = v.1.to_str() {
          value.push_str(vv);
        }

        map.push((v.0.to_string(), value))
      }
    }

    map
  }

  /// get all the pages of a website - requires calling website.scrape
  pub fn get_pages(&self) -> Vec<NPage> {
    let mut pages: Vec<NPage> = Vec::new();
    let raw_content = self.raw_content;

    if let Some(p) = self.inner.get_pages() {
      for page in p.iter() {
        pages.push(new_page(page, raw_content));
      }
    }

    pages
  }

  /// drain all links from storing
  pub fn drain_links(&mut self) -> Vec<String> {
    let links = self
      .inner
      .get_links()
      .iter()
      .map(|x| x.as_ref().to_string())
      .collect::<Vec<String>>();
    // drain for now until clear method exposure.
    self.inner.drain_links();
    links
  }

  /// clear all links and page data
  pub fn clear(&mut self) {
    self.inner.clear();
  }

  /// Set HTTP headers for request using [reqwest::header::HeaderMap](https://docs.rs/reqwest/latest/reqwest/header/struct.HeaderMap.html).
  #[pyo3(signature = (headers=None))]
  pub fn with_headers(
    mut slf: PyRefMut<'_, Self>,
    headers: Option<PyObject>,
  ) -> PyRefMut<'_, Self> {
    use std::str::FromStr;
    match headers {
      Some(obj) => {
        let mut h = spider::reqwest::header::HeaderMap::new();
        let py = slf.py();
        let dict = obj.downcast_bound::<pyo3::types::PyDict>(py);

        if let Ok(keys) = dict {
          for key in keys.into_iter() {
            let header_key = spider::reqwest::header::HeaderName::from_str(&key.0.to_string());

            if let Ok(hn) = header_key {
              let header_value = key.1.to_string();

              if let Ok(hk) = spider::reqwest::header::HeaderValue::from_str(&header_value) {
                h.append(hn, hk);
              }
            }
          }
          slf.inner.with_headers(Some(h));
        }
      }
      _ => {
        slf.inner.with_headers(None);
      }
    };

    slf
  }

  /// Add user agent to request.
  #[pyo3(signature = (user_agent=None))]
  pub fn with_user_agent(
    mut slf: PyRefMut<'_, Self>,
    user_agent: Option<String>,
  ) -> PyRefMut<'_, Self> {
    slf
      .inner
      .configuration
      .with_user_agent(user_agent.as_deref());
    slf
  }

  /// Respect robots.txt file.
  pub fn with_respect_robots_txt(
    mut slf: PyRefMut<'_, Self>,
    respect_robots_txt: bool,
  ) -> PyRefMut<'_, Self> {
    slf
      .inner
      .configuration
      .with_respect_robots_txt(respect_robots_txt);
    slf
  }

  /// Determine whether to collect all the resources found on pages.
  pub fn with_full_resources(
    mut slf: PyRefMut<'_, Self>,
    full_resources: bool,
  ) -> PyRefMut<'_, Self> {
    slf.inner.configuration.with_full_resources(full_resources);
    slf
  }

  /// Include subdomains detection.
  pub fn with_subdomains(mut slf: PyRefMut<'_, Self>, subdomains: bool) -> PyRefMut<'_, Self> {
    slf.inner.configuration.with_subdomains(subdomains);
    slf
  }

  /// Include tld detection.
  pub fn with_tld(mut slf: PyRefMut<'_, Self>, tld: bool) -> PyRefMut<'_, Self> {
    slf.inner.configuration.with_tld(tld);
    slf
  }

  /// Only use HTTP/2.
  pub fn with_http2_prior_knowledge(
    mut slf: PyRefMut<'_, Self>,
    http2_prior_knowledge: bool,
  ) -> PyRefMut<'_, Self> {
    slf
      .inner
      .configuration
      .with_http2_prior_knowledge(http2_prior_knowledge);
    slf
  }

  /// Max time to wait for request duration to milliseconds.
  #[pyo3(signature = (request_timeout=None))]
  pub fn with_request_timeout(
    mut slf: PyRefMut<'_, Self>,
    request_timeout: Option<u32>,
  ) -> PyRefMut<'_, Self> {
    slf
      .inner
      .configuration
      .with_request_timeout(match request_timeout {
        Some(d) => Some(Duration::from_millis(d.into())),
        _ => None,
      });
    slf
  }

  /// Set a crawl depth limit. If the value is 0 there is no limit.
  pub fn with_depth(mut slf: PyRefMut<'_, Self>, depth: usize) -> PyRefMut<'_, Self> {
    slf.inner.with_depth(depth);
    slf
  }

  /// Cache the page following HTTP rules.
  pub fn with_caching(mut slf: PyRefMut<'_, Self>, cache: bool) -> PyRefMut<'_, Self> {
    slf.inner.with_caching(cache);
    slf
  }

  /// Return the links found on the page in the channel subscriptions. This method does nothing if the `decentralized` is enabled.
  pub fn with_return_page_links(
    mut slf: PyRefMut<'_, Self>,
    return_page_links: bool,
  ) -> PyRefMut<'_, Self> {
    slf.inner.with_return_page_links(return_page_links);
    slf
  }

  /// Set the connection url for the chrome instance. This method does nothing if the `chrome` is not enabled.
  pub fn with_chrome_connection(
    mut slf: PyRefMut<'_, Self>,
    chome_connection: String,
  ) -> PyRefMut<'_, Self> {
    slf
      .inner
      .with_chrome_connection(if chome_connection.is_empty() {
        None
      } else {
        Some(chome_connection)
      });
    slf
  }

  /// Preserve the HOST header.
  pub fn with_preserve_host_header(
    mut slf: PyRefMut<'_, Self>,
    preserve: bool,
  ) -> PyRefMut<'_, Self> {
    slf.inner.with_preserve_host_header(preserve);
    slf
  }

  /// Wait for a delay. Should only be used for testing. This method does nothing if the `chrome` feature is not enabled.
  #[pyo3(signature = (timeout=None))]
  pub fn with_wait_for_delay(
    mut slf: PyRefMut<'_, Self>,
    timeout: Option<u64>,
  ) -> PyRefMut<'_, Self> {
    slf
      .inner
      .configuration
      .with_wait_for_delay(if timeout.is_some() {
        let duration = Duration::from_millis(timeout.unwrap_or_default());
        Some(WaitForDelay::new(Some(duration)))
      } else {
        None
      });

    slf
  }

  /// Wait for a CSS query selector. This method does nothing if the `chrome` feature is not enabled.
  #[pyo3(signature = (selector=None, timeout=None))]
  pub fn with_wait_for_selector(
    mut slf: PyRefMut<'_, Self>,
    selector: Option<String>,
    timeout: Option<u64>,
  ) -> PyRefMut<'_, Self> {
    slf
      .inner
      .configuration
      .with_wait_for_selector(if timeout.is_some() {
        let duration = Duration::from_millis(timeout.unwrap_or_default());
        Some(WaitForSelector::new(
          Some(duration),
          selector.unwrap_or_default().to_string(),
        ))
      } else {
        None
      });

    slf
  }

  /// add external domains.
  #[pyo3(signature = (external_domains=None))]
  pub fn with_external_domains(
    mut slf: PyRefMut<'_, Self>,
    external_domains: Option<Vec<String>>,
  ) -> PyRefMut<'_, Self> {
    slf.inner.with_external_domains(match external_domains {
      Some(ext) => Some(ext.into_iter()),
      _ => None,
    });
    slf
  }

  /// Set the crawling budget.
  #[pyo3(signature = (budget=None))]
  pub fn with_budget(
    mut slf: PyRefMut<'_, Self>,
    budget: Option<std::collections::HashMap<String, u32>>,
  ) -> PyRefMut<'_, Self> {
    use spider::hashbrown::hash_map::HashMap;

    match budget {
      Some(d) => {
        slf.inner.with_budget(Some(
          d.iter()
            .map(|(k, v)| (k.as_str(), *v))
            .collect::<HashMap<&str, u32>>(),
        ));
      }
      _ => (),
    }

    slf
  }

  /// Take a screenshot of the page when using chrome.
  #[pyo3(signature = (screenshot_configs=None))]
  pub fn with_screenshot<'a>(
    mut slf: PyRefMut<'a, Self>,
    screenshot_configs: Option<&Bound<'a, PyDict>>,
  ) -> PyRefMut<'a, Self> {
    if let Some(py_obj) = screenshot_configs {
      if let Ok(config_json) = pydict_to_json_value(py_obj) {
        match serde_json::from_value::<spider::configuration::ScreenShotConfig>(config_json) {
          Ok(configs) => {
            slf.inner.with_screenshot(Some(configs));
          }
          Err(e) => {
            spider::utils::log("", e.to_string());
          }
        }
      } else {
        spider::utils::log("Error extracting String from PyAny", "");
      }
    }

    slf
  }

  /// Use OpenAI to generate dynamic javascript snippets. Make sure to set the `OPENAI_API_KEY` env variable.
  #[pyo3(signature = (openai_configs=None))]
  pub fn with_openai<'a>(
    mut slf: PyRefMut<'a, Self>,
    openai_configs: Option<&Bound<'a, PyDict>>,
  ) -> PyRefMut<'a, Self> {
    if let Some(py_obj) = openai_configs {
      if let Ok(config_json) = pydict_to_json_value(py_obj) {
        match serde_json::from_value::<spider::configuration::GPTConfigs>(config_json) {
          Ok(configs) => {
            slf.inner.with_openai(Some(configs));
          }
          Err(e) => {
            spider::utils::log("", e.to_string());
          }
        }
      } else {
        spider::utils::log("Error extracting String from PyAny for OpenAI config", "");
      }
    }

    slf
  }

  /// Regex blacklist urls from the crawl
  #[pyo3(signature = (blacklist_url=None))]
  pub fn with_blacklist_url(
    mut slf: PyRefMut<'_, Self>,
    blacklist_url: Option<Vec<String>>,
  ) -> PyRefMut<'_, Self> {
    slf.inner.with_blacklist_url(match blacklist_url {
      Some(v) => {
        let mut blacklist: Vec<CompactString> = Vec::new();
        for item in v {
          blacklist.push(CompactString::new(item));
        }
        Some(blacklist)
      }
      _ => None,
    });

    slf
  }

  /// Regex whitelist urls from the crawl
  #[pyo3(signature = (whitelist_url=None))]
  pub fn with_whitelist_url(
    mut slf: PyRefMut<'_, Self>,
    whitelist_url: Option<Vec<String>>,
  ) -> PyRefMut<'_, Self> {
    slf.inner.with_whitelist_url(match whitelist_url {
      Some(v) => {
        let mut whitelist: Vec<CompactString> = Vec::new();
        for item in v {
          whitelist.push(CompactString::new(item));
        }
        Some(whitelist)
      }
      _ => None,
    });

    slf
  }

  /// Use network interception for the request to only allow content that matches the host. If the content is from a 3rd party it needs to be part of our include list.
  pub fn with_chrome_intercept(
    mut slf: PyRefMut<'_, Self>,
    chrome_intercept: bool,
    block_images: bool,
  ) -> PyRefMut<'_, Self> {
    let mut intercept_config =
      spider::features::chrome_common::RequestInterceptConfiguration::new(chrome_intercept);

    intercept_config.block_visuals = block_images;

    slf.inner.with_chrome_intercept(intercept_config);
    slf
  }

  /// Dangerously accept invalid certificates - this should be used as a last resort.
  pub fn with_danger_accept_invalid_certs(
    mut slf: PyRefMut<'_, Self>,
    accept_invalid_certs: bool,
  ) -> PyRefMut<'_, Self> {
    slf
      .inner
      .with_danger_accept_invalid_certs(accept_invalid_certs);
    slf
  }

  /// Wait for idle network request. This method does nothing if the `chrome` feature is not enabled.
  /// Set the timeout to 0 to disable the timeout.
  pub fn with_wait_for_idle_network(
    mut slf: PyRefMut<'_, Self>,
    wait_for_idle_network: bool,
    timeout: u64,
  ) -> PyRefMut<'_, Self> {
    slf
      .inner
      .with_wait_for_idle_network(if wait_for_idle_network {
        Some(WaitForIdleNetwork::new(if timeout == 0 {
          None
        } else {
          Some(core::time::Duration::from_millis(timeout))
        }))
      } else {
        None
      });
    slf
  }

  /// Setup cron jobs to run
  #[pyo3(signature = (cron_str, cron_type=None))]
  pub fn with_cron(
    mut slf: PyRefMut<'_, Self>,
    cron_str: String,
    cron_type: Option<String>,
  ) -> PyRefMut<'_, Self> {
    slf.inner.with_cron(
      cron_str.as_str(),
      if cron_type.unwrap_or_default() == "scrape" {
        spider::website::CronType::Scrape
      } else {
        spider::website::CronType::Crawl
      },
    );
    slf
  }

  /// Delay between request as ms.
  pub fn with_delay(mut slf: PyRefMut<'_, Self>, delay: u32) -> PyRefMut<'_, Self> {
    slf.inner.configuration.with_delay(delay.into());
    slf
  }

  /// Use proxies for request.
  #[pyo3(signature = (proxies=None))]
  pub fn with_proxies(
    mut slf: PyRefMut<'_, Self>,
    proxies: Option<Vec<String>>,
  ) -> PyRefMut<'_, Self> {
    slf.inner.configuration.with_proxies(proxies);
    slf
  }

  /// Use stealth mode for the request. This does nothing without the [chrome] flag enabled.
  pub fn with_stealth(mut slf: PyRefMut<'_, Self>, stealth_mode: bool) -> PyRefMut<'_, Self> {
    slf.inner.configuration.with_stealth(stealth_mode);
    slf
  }

  /// Run the crawl through Spider Cloud. The key is read from the
  /// SPIDER_CLOUD_API_KEY environment variable when it is not passed.
  #[pyo3(signature = (api_key=None, mode=None, return_format=None))]
  pub fn with_spider_cloud<'a>(
    mut slf: PyRefMut<'a, Self>,
    api_key: Option<&str>,
    mode: Option<&str>,
    return_format: Option<&str>,
  ) -> PyResult<PyRefMut<'a, Self>> {
    let config = SpiderCloudConfig::from_options(api_key, mode, return_format)
      .map_err(|e| PyValueError::new_err(e.to_string()))?;
    slf.inner.with_spider_cloud_config(config);
    Ok(slf)
  }

  /// Why Spider Cloud refused the last crawl, or None. A crawl that is not in
  /// the background raises this as a RuntimeError.
  #[getter]
  pub fn spider_cloud_error(&self) -> Option<String> {
    self.inner.get_spider_cloud_error().map(|e| e.to_string())
  }

  /// build the inner website - not required for all builder_steps
  pub fn build(mut slf: PyRefMut<'_, Self>) -> PyRefMut<'_, Self> {
    match slf.inner.build() {
      Ok(w) => slf.inner = w,
      _ => (),
    }
    slf
  }
}

/// a runner for handling crons
#[pyclass]
pub struct Cron {
  /// the runner task
  inner: spider::async_job::Runner,
  /// inner cron handle
  cron_handle: Option<JoinHandle<()>>,
}

#[pymethods]
impl Cron {
  /// stop the cron instance
  pub fn stop(mut slf: PyRefMut<'_, Self>) {
    match &slf.cron_handle {
      Some(h) => h.abort(),
      _ => (),
    };
    let py = slf.py();
    let runner = &mut slf.inner;
    py.allow_threads(|| get_runtime().block_on(async { runner.stop().await }));
  }
}
