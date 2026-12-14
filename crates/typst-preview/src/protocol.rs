//! Preview data-plane protocol helpers.

use reflexo_typst::debug_loc::DocumentPosition;
use serde::{Deserialize, Serialize};

/// WebSocket upgrade header for requesting bookmarks on this connection.
pub const OUTLINE_HEADER: &str = "X-Tinymist-Outline";
/// Version of the outline protocol sent in [`OUTLINE_HEADER`].
pub const OUTLINE_VERSION: &str = "1";
/// Prefix of the binary outline frame that precedes its matching page update.
pub const OUTLINE_PREFIX: &[u8] = b"outline-v1,";
/// Command name for a request to reveal a bookmark's source in the editor.
pub const OUTLINE_SOURCE: &str = "outline-source-v1";

/// A heading in the document's bookmark tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bookmark {
    /// Plain text from the compiled heading body.
    pub title: String,
    /// One-based page number and coordinates in points, if available.
    pub position: Option<DocumentPosition>,
    /// Direct child bookmarks in document order.
    pub children: Vec<Bookmark>,
}

/// The complete bookmark tree for a compiled document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutlineSnapshot {
    /// Snapshot ID used for source lookups on this connection.
    pub revision: u64,
    /// Top-level bookmarks in document order. An empty list means the
    /// document has no bookmarks.
    pub items: Vec<Bookmark>,
}

impl OutlineSnapshot {
    /// Encodes this snapshot as JSON prefixed with [`OUTLINE_PREFIX`].
    pub fn encode(&self) -> serde_json::Result<Vec<u8>> {
        let mut bytes = OUTLINE_PREFIX.to_vec();
        serde_json::to_writer(&mut bytes, self)?;
        Ok(bytes)
    }
}

/// A reference to a bookmark in an [`OutlineSnapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutlineRow {
    /// The snapshot's [revision](OutlineSnapshot::revision).
    pub revision: u64,
    /// Zero-based index in a preorder traversal of the entire bookmark tree.
    pub index: usize,
}

impl OutlineRow {
    /// Encodes a request to reveal this bookmark's source in the editor.
    pub fn source_request(self) -> String {
        format!("{OUTLINE_SOURCE} {} {}", self.revision, self.index)
    }

    /// Parses a source request containing a revision and a row index.
    pub(crate) fn parse(message: &str) -> Option<Self> {
        let mut parts = message.split_ascii_whitespace();
        if parts.next()? != OUTLINE_SOURCE {
            return None;
        }
        let revision = parts.next()?.parse().ok()?;
        let index = parts.next()?.parse().ok()?;
        parts.next().is_none().then_some(Self { revision, index })
    }
}

/// Prefix for incremental vector document updates.
pub const DIFF_V1_PREFIX: &[u8] = b"diff-v1,";

/// Prefix for a full current vector document update.
pub const NEW_PREFIX: &[u8] = b"new,";

/// A preview data-plane frame with its prefix stripped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewDataFrame<'a> {
    /// An incremental update.
    DiffV1(&'a [u8]),
    /// A full current update. Clients must reset their render state before
    /// merging the payload.
    FullCurrent(&'a [u8]),
}

/// Splits a preview data-plane binary frame into its event kind and payload.
pub fn split_preview_data_frame(bytes: &[u8]) -> Option<PreviewDataFrame<'_>> {
    if let Some(payload) = bytes.strip_prefix(DIFF_V1_PREFIX) {
        Some(PreviewDataFrame::DiffV1(payload))
    } else {
        bytes
            .strip_prefix(NEW_PREFIX)
            .map(PreviewDataFrame::FullCurrent)
    }
}

/// Converts a complete initial incremental update into a full-current update.
///
/// A fresh incremental renderer emits a self-contained `diff-v1,` payload. The
/// full-current data-plane event uses the same payload format with a `new,`
/// prefix so clients reset their local state before merging it.
pub fn full_current_frame_from_delta(delta_frame: &[u8]) -> Option<Vec<u8>> {
    let payload = delta_frame.strip_prefix(DIFF_V1_PREFIX)?;
    Some([NEW_PREFIX, payload].concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_request_is_scoped_and_strict() {
        let row = OutlineRow {
            revision: 7,
            index: 0,
        };
        assert_eq!(OutlineRow::parse(&row.source_request()), Some(row));
        for bad in [
            "",
            "outline-source-v1",
            "outline-source-v1 1 -1",
            "outline-source-v1 7 0 extra",
            "outline-source-v2 7 0",
            "outline-source-v1 18446744073709551616 0",
        ] {
            assert_eq!(OutlineRow::parse(bad), None);
        }
    }
}
