//! kramer: blazing-fast bulk remover for your TikTok reposts.
//!
//! The driver launches (or re-attaches to) a Chromium-based browser with its
//! own persistent profile, talks to it over a single raw Chrome DevTools
//! Protocol websocket, and walks your Reposts list un-reposting each video
//! with trusted input events. DOM probes run inside the page, in an isolated
//! JavaScript world, so every decision costs exactly one round trip.

pub mod browser;
pub mod cdp;
pub mod cli;
pub mod remover;
