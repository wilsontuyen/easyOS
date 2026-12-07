//! UI resources are separate from file names, editor contents and diagnostic IDs.
use core::sync::atomic::{AtomicU8, Ordering};

#[path = "language_data.rs"]
mod data;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Language {
    Vietnamese = 0,
    English = 1,
}

static CURRENT: AtomicU8 = AtomicU8::new(if cfg!(feature = "english-default") { 1 } else { 0 });

pub fn language() -> Language {
    if CURRENT.load(Ordering::Relaxed) == 1 { Language::English } else { Language::Vietnamese }
}

pub fn set_language(language: Language) {
    CURRENT.store(language as u8, Ordering::Relaxed);
}

/// Call only for UI resources. Unknown strings are returned without alteration.
pub fn tr(source: &str) -> &str {
    if language() == Language::Vietnamese {
        return source;
    }
    data::ENGLISH.binary_search_by_key(&source, |&(key, _)| key)
        .map_or(source, |index| data::ENGLISH[index].1)
}
