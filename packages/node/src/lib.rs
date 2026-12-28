#![deny(clippy::all)]

#[macro_use]
extern crate napi_derive;

pub mod npage;
pub mod nwebsite;
pub mod page;
pub mod shortcut;
pub mod website;

pub use npage::{NPage, page_title};
pub use nwebsite::NWebsite;
pub use page::Page;
pub use shortcut::crawl;
pub use website::Website;
/// convert types to different types
mod conversions;
