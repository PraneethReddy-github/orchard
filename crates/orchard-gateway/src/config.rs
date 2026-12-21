use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use crate::pairing::Pairing;

#[derive(Debug, Clone)]
pub struct Limits {
    /// Largest request head.
    pub header: usize,
    /// How long a request or a response may make no progress.
    pub idle: Duration,
    pub handshake: Duration,
    /// How long the person has to answer a pairing request.
    pub pairing_wait: Duration,
    pub text: u64,
    pub image: u64,
    pub json: u64,
    /// Largest single file in an offer.
    pub file: u64,
    /// Largest sum of the files in one offer.
    pub offer: u64,
    /// Image bodies that are held in memory at the same time, across all requests.
    pub image_buffers: usize,
    pub connections: usize,
    pub per_address: usize,
    /// Failed authentications per address and minute before 429.
    pub failures: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            header: 16 * 1024,
            idle: Duration::from_secs(45),
            handshake: Duration::from_secs(10),
            pairing_wait: Duration::from_secs(45),
            text: 1024 * 1024,
            image: 32 * 1024 * 1024,
            json: 64 * 1024,
            file: 8 * 1024 * 1024 * 1024,
            offer: 64 * 1024 * 1024 * 1024,
            image_buffers: 4,
            connections: 64,
            per_address: 8,
            failures: 10,
        }
    }
}

#[derive(Clone)]
pub struct Config {
    /// Exactly these addresses are bound. Nothing is added.
    pub bind: Vec<SocketAddr>,
    /// PEM files, read again when they change.
    pub certificate: PathBuf,
    pub key: PathBuf,
    pub reload_every: Duration,
    pub pairing: Pairing,
    pub limits: Limits,
}

impl Config {
    pub fn new(
        bind: Vec<SocketAddr>,
        certificate: PathBuf,
        key: PathBuf,
        pairing: Pairing,
    ) -> Self {
        Self {
            bind,
            certificate,
            key,
            reload_every: Duration::from_secs(60),
            pairing,
            limits: Limits::default(),
        }
    }
}
