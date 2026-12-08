#![cfg_attr(not(all(windows, feature = "desktop")), forbid(unsafe_code))]
#![cfg_attr(all(windows, feature = "desktop"), deny(unsafe_code))]
#![deny(unused_must_use)]

#[cfg(any(feature = "custom-openai", feature = "custom-openai-webpki"))]
pub mod chatgpt_auth;

#[cfg(feature = "app-benchmark")]
pub mod app_benchmark;
#[cfg(feature = "desktop")]
pub mod completion;
#[cfg(any(feature = "custom-openai", feature = "custom-openai-webpki"))]
pub mod custom_openai;
#[cfg(feature = "web-search")]
pub mod file_tools;
pub mod inference;
#[cfg(feature = "desktop")]
pub mod llama_cpp;
#[cfg(feature = "desktop")]
pub mod managed_process;
#[cfg(feature = "desktop")]
pub mod neural_tts;
#[cfg(feature = "desktop")]
pub mod opencode;
#[cfg(any(
    feature = "desktop",
    feature = "custom-openai",
    feature = "custom-openai-webpki"
))]
mod owned_loopback;
#[cfg(feature = "web-search")]
pub mod search;
#[cfg(feature = "web-search")]
pub mod search_control;
#[cfg(any(
    feature = "desktop",
    feature = "custom-openai",
    feature = "custom-openai-webpki"
))]
mod sse;
#[cfg(all(
    test,
    any(
        feature = "desktop",
        feature = "custom-openai",
        feature = "custom-openai-webpki"
    )
))]
mod test_support;
#[cfg(feature = "web-search")]
pub mod web;
#[cfg(feature = "desktop")]
pub mod wsl;
