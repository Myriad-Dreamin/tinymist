//! Preview data-plane protocol handling for the Vello viewer.

use std::sync::Arc;

use reflexo::debug_loc::DocumentPosition;
use tinymist_preview::protocol::{
    OUTLINE_PREFIX, OutlineRow, OutlineSnapshot, PreviewDataFrame, split_preview_data_frame,
};

/// Pending and published outline snapshots for one preview connection.
#[derive(Default)]
pub struct OutlineStream {
    pending: Option<serde_json::Result<OutlineSnapshot>>,
    published: Option<Arc<OutlineSnapshot>>,
    refreshing: bool,
}

impl OutlineStream {
    /// Stages an outline frame until the matching pages render.
    ///
    /// Returns `true` for any outline frame, including one with invalid JSON.
    pub fn stage(&mut self, bytes: &[u8]) -> bool {
        let Some(json) = bytes.strip_prefix(OUTLINE_PREFIX) else {
            return false;
        };
        self.pending = Some(serde_json::from_slice(json));
        true
    }

    /// Returns the outline for the pages that just rendered.
    ///
    /// The viewer publishes the staged tree even if it has no bookmarks.
    /// If parsing failed, it clears the outline and returns `None`.
    /// If no outline frame arrived, it keeps the previous tree for an
    /// incremental update and clears it for a full refresh.
    pub fn rendered(&mut self, full: bool) -> Option<Arc<OutlineSnapshot>> {
        self.refreshing = false;
        match self.pending.take() {
            Some(Ok(snapshot)) => self.published = Some(Arc::new(snapshot)),
            Some(Err(err)) => {
                log::warn!("Ignoring invalid preview outline: {err}");
                self.published = None;
            }
            None if full => self.published = None,
            None => {}
        }
        self.published.clone()
    }

    /// Discards both snapshots and returns whether to request a full refresh.
    /// Only the first failure in a row triggers a retry.
    pub fn render_failed(&mut self) -> bool {
        self.pending = None;
        self.published = None;
        !std::mem::replace(&mut self.refreshing, true)
    }

    /// Encodes a source request only for the currently published snapshot.
    /// A new connection can reuse a revision number.
    pub fn source_request(&self, snapshot: &Arc<OutlineSnapshot>, index: usize) -> Option<String> {
        Arc::ptr_eq(self.published.as_ref()?, snapshot).then(|| {
            OutlineRow {
                revision: snapshot.revision,
                index,
            }
            .source_request()
        })
    }
}

/// Parses the candidate positions for an editor's scroll request.
/// A source span can appear in several places in the preview.
pub fn editor_jump_from_bytes(bytes: &[u8]) -> Option<Vec<DocumentPosition>> {
    let text = std::str::from_utf8(bytes.strip_prefix(b"jump,")?).ok()?;
    let positions: Vec<_> = text
        .split(',')
        .filter_map(|entry| {
            let mut fields = entry.split_ascii_whitespace();
            let pos = DocumentPosition {
                page_no: fields.next()?.parse().ok()?,
                x: fields.next()?.parse().ok()?,
                y: fields.next()?.parse().ok()?,
            };
            (fields.next().is_none() && pos.page_no > 0 && pos.x.is_finite() && pos.y.is_finite())
                .then_some(pos)
        })
        .collect();
    (!positions.is_empty()).then_some(positions)
}

/// A preview vector document update ready to merge into the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewUpdate<'a> {
    /// Whether the viewer must reset client-side state before merging.
    pub reset_before_merge: bool,
    /// The serialized vector document payload without the data-plane prefix.
    pub payload: &'a [u8],
}

/// Parses a preview data-plane frame into a viewer update.
pub fn preview_update_from_bytes(bytes: &[u8]) -> Option<PreviewUpdate<'_>> {
    match split_preview_data_frame(bytes)? {
        PreviewDataFrame::DiffV1(payload) => Some(PreviewUpdate {
            reset_before_merge: false,
            payload,
        }),
        PreviewDataFrame::FullCurrent(payload) => Some(PreviewUpdate {
            reset_before_merge: true,
            payload,
        }),
    }
}

#[cfg(test)]
mod tests {
    use tinymist_preview::protocol::{DIFF_V1_PREFIX, NEW_PREFIX};

    use super::*;

    #[test]
    fn editor_jump_keeps_multiple_occurrences_and_ignores_invalid_entries() {
        let targets = editor_jump_from_bytes(b"jump,1 42 67.421,invalid,3 15 16").unwrap();
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].page_no, 1);
        assert_eq!(targets[0].y, 67.421);
        assert_eq!(targets[1].page_no, 3);
        for invalid in [
            b"jump,".as_slice(),
            b"jump,0 1 2,1 NaN 3,1 1 inf,2 1,1 2 3 4",
            b"jump,\xff",
            b"new,1 2 3",
            b"viewport,1 2 3",
        ] {
            assert!(editor_jump_from_bytes(invalid).is_none());
        }
    }

    #[test]
    fn outlines_are_published_with_pages_and_scoped_to_their_connection() {
        let mut stream = OutlineStream::default();
        let tree = OutlineSnapshot {
            revision: 5,
            items: vec![],
        }
        .encode()
        .unwrap();
        assert!(!stream.stage(b"new,pages"));
        assert!(stream.rendered(true).is_none()); // Page-only server.
        assert!(stream.stage(&tree));
        let first = stream.rendered(true).unwrap();
        assert!(Arc::ptr_eq(&first, &stream.rendered(false).unwrap()));
        assert_eq!(
            stream.source_request(&first, 3).unwrap(),
            "outline-source-v1 5 3"
        );
        assert!(stream.stage(b"outline-v1,broken"));
        assert!(stream.source_request(&first, 3).is_some());
        assert!(stream.rendered(false).is_none());
        assert!(stream.source_request(&first, 3).is_none());
        let mut reconnected = OutlineStream::default();
        reconnected.stage(&tree);
        let second = reconnected.rendered(true).unwrap();
        assert!(reconnected.source_request(&first, 3).is_none());
        assert!(reconnected.source_request(&second, 3).is_some());
        assert!(reconnected.rendered(true).is_none());
    }

    #[test]
    fn failed_render_clears_both_trees_and_retries_once() {
        let mut stream = OutlineStream::default();
        let tree = OutlineSnapshot {
            revision: 8,
            items: vec![],
        }
        .encode()
        .unwrap();
        stream.stage(&tree);
        let old = stream.rendered(true).unwrap();
        stream.stage(&tree);
        assert!(stream.render_failed());
        assert!(stream.source_request(&old, 0).is_none());
        assert!(!stream.render_failed());
        assert!(stream.rendered(false).is_none());
        stream.stage(&tree);
        assert!(stream.rendered(true).is_some());
        assert!(stream.render_failed());
    }

    #[test]
    fn diff_v1_frame_merges_without_reset() {
        let frame = [DIFF_V1_PREFIX, b"x"].concat();

        let update = preview_update_from_bytes(&frame).expect("diff-v1 should be accepted");

        assert!(!update.reset_before_merge);
        assert_eq!(update.payload, b"x");
    }

    #[test]
    fn full_current_frame_resets_before_merge() {
        let frame = [NEW_PREFIX, b"x"].concat();

        let update = preview_update_from_bytes(&frame).expect("new should be accepted");

        assert!(update.reset_before_merge);
        assert_eq!(update.payload, b"x");
    }
}
