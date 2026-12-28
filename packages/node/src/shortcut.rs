use crate::NPage;
use crate::NWebsite;

#[napi]
/// crawl a website using HTTP gathering all links and html.
pub async fn crawl(url: String, raw_content: Option<bool>) -> NWebsite {
  let mut website = spider::website::Website::new(&url);
  let mut pages = website.subscribe_unbounded();
  let raw_content = raw_content.unwrap_or_default();

  // The pages end when the crawl drops the website.
  spider::tokio::spawn(async move {
    website.crawl_raw().await;
  });

  let mut found = Vec::new();

  while let Some(res) = pages.recv().await {
    found.push(NPage::new(&res, raw_content))
  }

  let links = found.iter().map(|x| x.url.clone()).collect::<Vec<String>>();

  NWebsite {
    links,
    pages: found,
  }
}
