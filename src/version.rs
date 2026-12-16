//! The running build's version and commit. Release images set both from the
//! release workflow's build args (CORTANA_VERSION / CORTANA_COMMIT env); a
//! local build falls back to /VERSION (read at compile time) marked "+local".

use std::sync::OnceLock;

fn from_env(name: &str) -> Option<&'static str> {
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .map(|v| &*Box::leak(v.into_boxed_str()))
}

pub fn version() -> &'static str {
    static V: OnceLock<&'static str> = OnceLock::new();
    V.get_or_init(|| {
        from_env("CORTANA_VERSION").unwrap_or(concat!(env!("CORTANA_FILE_VERSION"), "+local"))
    })
}

pub fn commit() -> &'static str {
    static C: OnceLock<&'static str> = OnceLock::new();
    C.get_or_init(|| from_env("CORTANA_COMMIT").unwrap_or("unknown"))
}
