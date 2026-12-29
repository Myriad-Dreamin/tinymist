use std::sync::Arc;

use futures::{SinkExt, StreamExt};
use reflexo_typst::debug_loc::DocumentPosition;
use tinymist_std::error::IgnoreLogging;
use tokio::sync::{broadcast, mpsc};

use super::{
    editor::EditorActorRequest,
    render::{OutlineSources, RenderActorRequest, RenderedFrame},
};
use crate::{
    DataPlane,
    protocol::{OUTLINE_SOURCE, OutlineRow},
};
use crate::{ViewerWindowStateMessage, WsMessage, actor::editor::DocToSrcJumpResolveRequest};

// pub type CursorPosition = DocumentPosition;
pub type SrcToDocJumpInfo = DocumentPosition;

#[derive(Debug, Clone)]
pub enum WebviewActorRequest {
    ViewportPosition(DocumentPosition),
    SrcToDocJump(Vec<SrcToDocJumpInfo>),
    // CursorPosition(CursorPosition),
}

fn position_req(
    event: &'static str,
    DocumentPosition { page_no, x, y }: DocumentPosition,
) -> String {
    format!("{event},{page_no} {x} {y}")
}

fn positions_req(event: &'static str, positions: Vec<DocumentPosition>) -> String {
    format!("{event},")
        + &positions
            .iter()
            .map(|DocumentPosition { page_no, x, y }| format!("{page_no} {x} {y}"))
            .collect::<Vec<_>>()
            .join(",")
}

pub struct WebviewActor<'a, C> {
    webview_websocket_conn: std::pin::Pin<&'a mut C>,
    frames: mpsc::UnboundedReceiver<RenderedFrame>,
    mailbox: broadcast::Receiver<WebviewActorRequest>,
    plane: DataPlane,
    outline: Option<OutlineSources>,
}

impl<'a, C> WebviewActor<'a, C> {
    pub fn new(
        websocket_conn: std::pin::Pin<&'a mut C>,
        frames: mpsc::UnboundedReceiver<RenderedFrame>,
        plane: &DataPlane,
    ) -> Self {
        Self {
            webview_websocket_conn: websocket_conn,
            frames,
            mailbox: plane.webview_tx.subscribe(),
            plane: plane.clone(),
            outline: None,
        }
    }

    fn reveal_heading(&self, row: OutlineRow) -> Option<()> {
        let sources = self.outline.as_ref()?;
        if row.revision != sources.revision {
            return None;
        }
        let target = sources.targets.get(row.index)?;
        let view = sources.view.upgrade()?;
        let current_document = || {
            if self
                .plane
                .controller_attached
                .as_ref()
                .is_some_and(|connected| !*connected.borrow())
            {
                return None;
            }
            let doc = self.plane.doc_sender.read();
            Arc::ptr_eq(doc.as_ref()?, &view).then_some(doc)
        };
        // Do the potentially long forward scan without blocking compilation.
        drop(current_document()?);
        let info = target.resolve(view.as_ref())?;
        // Hold the read lock only through the final check and nonblocking send.
        let _current = current_document()?;
        self.plane
            .editor_tx
            .send(EditorActorRequest::DocToSrcJump(info))
            .ok()
    }
}

impl<C> WebviewActor<'_, C>
where
    C: futures::Sink<WsMessage, Error = reflexo_typst::Error>
        + futures::Stream<Item = Result<WsMessage, reflexo_typst::Error>>,
{
    async fn send_frame(&mut self, frame: RenderedFrame) -> Result<(), reflexo_typst::Error> {
        if let Some(update) = frame.outline {
            let bytes = update.snapshot.encode().unwrap_or_else(|err| {
                // Signal unavailable metadata rather than leaving stale rows active.
                log::warn!("Could not encode preview outline: {err}");
                crate::protocol::OUTLINE_PREFIX.to_vec()
            });
            self.webview_websocket_conn
                .send(WsMessage::Binary(bytes.into()))
                .await?;
            self.outline = Some(update.sources);
        }
        self.webview_websocket_conn
            .send(WsMessage::Binary(frame.bytes.into()))
            .await
    }

    pub async fn run(mut self) {
        loop {
            tokio::select! {
                Ok(msg) = self.mailbox.recv() => {
                    log::trace!("WebviewActor: received message from mailbox: {msg:?}");
                    match msg {
                        WebviewActorRequest::SrcToDocJump(jump_info) => {
                            let msg = positions_req("jump", jump_info);
                            self.webview_websocket_conn.send(WsMessage::Binary(msg.into()))
                              .await.log_error("WebViewActor");
                        }
                        WebviewActorRequest::ViewportPosition(jump_info) => {
                            let msg = position_req("viewport", jump_info);
                            self.webview_websocket_conn.send(WsMessage::Binary(msg.into()))
                              .await.log_error("WebViewActor");
                        }
                    }
                }
                Some(frame) = self.frames.recv() => {
                    let _scope = typst_timing::TimingScope::new("webview_actor_send_svg");
                    if let Err(err) = self.send_frame(frame).await {
                        log::info!("WebviewActor: cannot send preview frame: {err}");
                        break;
                    }
                }
                msg = self.webview_websocket_conn.next() => {
                    let Some(msg) = msg else { break };
                    log::trace!("WebviewActor: received message from websocket: {msg:?}");
                    let Ok(msg) = msg else {
                        log::info!("WebviewActor: no more messages from websocket: {}", msg.unwrap_err());
                      break;
                    };
                    let msg = match msg {
                        WsMessage::Text(msg) => msg,
                        WsMessage::Ping(msg) => {
                            let _ = self.webview_websocket_conn.send(WsMessage::Pong(msg)).await;
                            continue;
                        },
                        WsMessage::Pong(..) => {
                            continue;
                        },
                        _ =>  {
                            log::info!("WebviewActor: received non-text message from websocket: {msg:?}");
                            let _ = self.webview_websocket_conn.send(WsMessage::Text(format!("Webview Actor: error, received non-text message: {msg:?}")))
                            .await;
                            break;
                        }
                    };
                    if msg == "current" {
                        self.plane.renderer_tx.send(RenderActorRequest::RenderFullLatest).log_error("WebViewActor");
                    } else if msg.starts_with(OUTLINE_SOURCE) {
                        if let Some(row) = OutlineRow::parse(&msg) {
                            self.reveal_heading(row);
                        }
                    } else if msg.starts_with("srclocation") {
                        let location = msg.split(' ').nth(1).unwrap();
                        self.plane.editor_tx.send(EditorActorRequest::DocToSrcJumpResolve(
                            DocToSrcJumpResolveRequest {
                                span: location.trim().to_owned(),
                            },
                        )).log_error("WebViewActor");
                    } else if msg.starts_with("outline-sync") {
                        let location = msg.split(',').nth(1).unwrap();
                        let location = location.split(' ').collect::<Vec::<&str>>();
                        let page_no = location[0].parse().unwrap();
                        let x = location.get(1).map(|s| s.parse().unwrap()).unwrap_or(0.);
                        let y = location.get(2).map(|s| s.parse().unwrap()).unwrap_or(0.);
                        let pos = DocumentPosition { page_no, x, y };

                        self.plane.webview_tx.send(WebviewActorRequest::ViewportPosition(pos)).log_error("WebViewActor");
                    } else if msg.starts_with("src-point") {
                        let path = msg.split(' ').nth(1).unwrap();
                        let path = serde_json::from_str(path);
                        if let Ok(path) = path {
                            self.plane.renderer_tx.send(RenderActorRequest::WebviewResolveFrameLoc(path)).log_error("WebViewActor");
                        };
                    } else if let Some(state) = msg.strip_prefix("viewer-window-state ") {
                        if let Ok(state) = serde_json::from_str::<ViewerWindowStateMessage>(state) {
                            self.plane.editor_tx.send(EditorActorRequest::ViewerWindowState(state)).log_error("WebViewActor");
                        };
                    } else {
                        let err = self.webview_websocket_conn.send(WsMessage::Text(format!("error, received unknown message: {msg}"))).await;
                        log::info!("WebviewActor: received unknown message from websocket: {msg} {err:?}");
                        break;
                    }
                }
                else => {
                    break;
                }
            }
        }
        log::info!("WebviewActor: exiting");
    }
}

#[cfg(test)]
#[test]
fn only_current_rows_reach_an_attached_editor() {
    use crate::outline::{snapshot, tests::compile_view};

    let view = compile_view("= First");
    let (_, targets) = snapshot(&view.doc().unwrap(), 7);
    let (controller, attached) = tokio::sync::watch::channel(false);
    let (editor_tx, mut editor) = mpsc::unbounded_channel();
    let plane = DataPlane {
        controller_attached: Some(attached),
        format: tinymist_task::ExportTarget::Paged,
        span_interner: Default::default(),
        webview_tx: broadcast::channel(1).0,
        editor_tx,
        enable_partial_rendering: false,
        invert_colors: String::new(),
        renderer_tx: broadcast::channel(1).0,
        doc_sender: Arc::new(parking_lot::RwLock::new(Some(view.clone()))),
    };
    let socket = std::pin::pin!(());
    let mut actor = WebviewActor::new(socket, mpsc::unbounded_channel().1, &plane);
    let row = OutlineRow {
        revision: 7,
        index: 0,
    };
    actor.outline = Some(OutlineSources {
        revision: row.revision,
        targets,
        view: Arc::downgrade(&view),
    });

    actor.reveal_heading(row);
    controller.send(true).unwrap();
    actor.reveal_heading(OutlineRow { revision: 6, ..row });
    actor.reveal_heading(OutlineRow { index: 1, ..row });
    assert!(editor.is_empty());
    for _ in 0..2 {
        actor.reveal_heading(row);
        assert!(matches!(
            editor.try_recv(),
            Ok(EditorActorRequest::DocToSrcJump(_))
        ));
        assert!(editor.is_empty());
    }
    // The old view can still be alive while the new pages are in flight.
    *plane.doc_sender.write() = Some(compile_view("= Replacement"));
    actor.reveal_heading(row);
    assert!(editor.is_empty());
}
