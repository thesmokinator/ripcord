//! ripcord library: backup engine for iCloud Photos / iCloud Drive to
//! local folders and S3, with optional age encryption.

pub mod config;
pub mod dest;
pub mod encrypt;
pub mod log;
pub mod macos;
pub mod manifest;
pub mod photos;
pub mod progress;
pub mod run;
pub mod s3;
pub mod source;
