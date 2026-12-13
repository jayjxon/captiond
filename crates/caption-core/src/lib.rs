//! CEA-608/708 closed-caption extraction from MPEG-TS / H.264 streams.
//!
//! The pipeline is layered:
//! - [`ts`]: incremental MPEG-TS demuxer (PAT/PMT, PES assembly)
//! - [`h264`]: H.264 Annex B scan + A/53 `cc_data` SEI extraction
//! - [`cea608`]: CEA-608 decoder
//! - [`cea708`]: CEA-708 (DTVCC) decoder
//! - [`Captions`]: end-to-end extractor producing timed cues

pub mod cea608;
pub mod cea708;
pub mod h264;
pub mod ts;

mod extract;

pub use extract::*;
