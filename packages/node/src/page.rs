use napi::bindgen_prelude::Reference;
use napi::{Env, JsObject};

/// a simple page object
#[napi]
#[derive(Default)]
pub struct Page {
  /// the page object from spider
  inner: Option<spider::page::Page>,
  /// selectors
  selectors: Option<spider::RelativeSelectors>,
  /// The url for the page.
  pub url: String,
  /// The website crawling subdomain pages?
  pub subdomains: Option<bool>,
  /// The website crawling TLD pages?
  pub tld: Option<bool>,
  /// The HTTP status code.
  pub status_code: u16,
}

#[napi]
impl Page {
  #[napi(constructor)]
  /// a new page
  pub fn new(url: String, subdomains: Option<bool>, tld: Option<bool>) -> Self {
    Page {
      url,
      subdomains,
      tld,
      ..Default::default()
    }
  }

  #[napi(ts_return_type = "Promise<this>")]
  /// get the page content
  // An async method that returns `&Self` resolves with a stale handle, which can
  // hang Node.js. A `Reference` stays valid until the promise resolves.
  pub fn fetch(&self, env: Env, mut this: Reference<Page>) -> napi::Result<JsObject> {
    env.execute_tokio_future(
      async move {
        this.load().await;
        Ok(this)
      },
      |_, this| Ok(this),
    )
  }

  #[napi]
  /// all links on the page
  pub async fn get_links(&self) -> Vec<String> {
    match &self.selectors {
      Some(selectors) => match &self.inner {
        Some(inner) => {
          let links = inner.clone().links(&selectors, &None).await;
          links
            .into_iter()
            .map(|i| i.as_ref().to_string())
            .collect::<Vec<String>>()
        }
        _ => Default::default(),
      },
      _ => Default::default(),
    }
  }

  #[napi]
  /// get the html for the page
  pub fn get_html(&self) -> String {
    match &self.inner {
      Some(inner) => inner.get_html(),
      _ => Default::default(),
    }
  }

  #[napi]
  /// get the bytes for the page
  pub fn get_bytes(&self) -> &[u8] {
    match &self.inner {
      Some(inner) => inner.get_html_bytes_u8(),
      _ => Default::default(),
    }
  }
}

impl Page {
  async fn load(&mut self) {
    use spider::{
      lazy_static::lazy_static, reqwest::Client, reqwest_middleware::ClientWithMiddleware,
    };
    lazy_static! {
      /// top level single page client to re-use.
      pub static ref PAGE_CLIENT: ClientWithMiddleware = {
        let reqwest_client = Client::builder().build().unwrap_or_default();
        let client = spider::reqwest_middleware::ClientBuilder::new(reqwest_client).build();

        client
      };
    }
    let page = spider::page::Page::new_page(&self.url, &PAGE_CLIENT).await;
    self.status_code = page.status_code.into();
    self.inner = Some(page);
    self.selectors = Some(spider::page::get_page_selectors(
      &self.url,
      self.subdomains.unwrap_or_default(),
      self.tld.unwrap_or_default(),
    ));
  }
}
