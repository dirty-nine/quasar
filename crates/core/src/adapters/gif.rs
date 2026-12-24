//! GIFs are counted like other photos but always left as they are.

use crate::compressor::Compressor;
use crate::{Error, Mode, Result, Settings, SkipReason};
use std::path::Path;

pub struct GifAdapter;

impl Compressor for GifAdapter {
    fn id(&self) -> &'static str {
        "gif"
    }

    fn supports(&self, ext: &str, _mode: &Mode) -> bool {
        ext == "gif"
    }

    fn techniques(&self) -> &'static [&'static str] {
        &[]
    }

    fn compress(&self, _input: &Path, _output: &Path, _s: &Settings) -> Result<()> {
        Err(Error::skip(SkipReason::Unsupported, "GIFs are left as they are"))
    }
}
