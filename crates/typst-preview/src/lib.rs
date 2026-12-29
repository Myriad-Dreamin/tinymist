// todo: remove me
#![allow(missing_docs)]

mod actor;
mod debug_loc;
mod outline;
pub mod protocol;

pub use crate::actor::editor::{
    CompileStatus, ControlPlaneMessage, ControlPlaneResponse, ControlPlaneRx, ControlPlaneTx,
    PanelScrollByPositionRequest,
};
pub use crate::outline::Outline;

use std::sync::{Arc, OnceLock};
use std::{borrow::Cow, collections::HashMap, future::Future, path::PathBuf, pin::Pin};

use bytes::Bytes;
use futures::sink::SinkExt;
use reflexo_typst::Error;
use reflexo_typst::args::TaskWhen;
use reflexo_typst::debug_loc::{DocumentPosition, SourceSpanOffset};
use serde::{Deserialize, Serialize};
use tinymist_std::error::IgnoreLogging;
use tinymist_std::typst::TypstDocument;
use tinymist_task::ExportTarget;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinSet;
use typst::{introspection::PagedPosition, syntax::Span};

use crate::actor::editor::{EditorActor, EditorActorRequest};
use crate::actor::html::HtmlRenderActor;
use crate::actor::render::RenderActorRequest;
use crate::actor::webview::WebviewActorRequest;
use crate::debug_loc::SpanInterner;

type StopFuture = Pin<Box<dyn Future<Output = ()> + Send + Sync>>;

/// Configure the preview mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
pub enum PreviewMode {
    /// Would like to preview a regular document.
    #[cfg_attr(feature = "clap", clap(name = "document"))]
    Document,

    /// Would like to preview slides.
    #[cfg_attr(feature = "clap", clap(name = "slide"))]
    Slide,
}

/// Configure the preview service.
#[derive(Debug, Clone, Default)]
pub struct PreviewConfig {
    /// Configure the preview output format.
    pub format: ExportTarget,
    /// Enable partial rendering.
    pub enable_partial_rendering: bool,
    /// Configure the refresh style of the preview.
    pub refresh_style: TaskWhen,
    /// The invert colors setting for the preview.
    pub invert_colors: String,
}

/// Gets the HTML for the frontend by a given preview mode and server to connect
pub fn frontend_html(html: &str, mode: PreviewMode, to: &str, page_title: &str) -> String {
    let mode = match mode {
        PreviewMode::Document => "Doc",
        PreviewMode::Slide => "Slide",
    };
    let page_title = escape_html_text(page_title);

    html.replace("ws://127.0.0.1:23625", to)
        .replace(
            "preview-arg:previewMode:Doc",
            format!("preview-arg:previewMode:{mode}").as_str(),
        )
        .replace("preview-arg:pageTitle:", &page_title)
}

// TODO: Drop this local copy after upstreaming the fix to reflexo's vendored
// XML escape helper, which still predates
// https://github.com/netvl/xml-rs/commit/59d629458f596611f6627357e522af4d7bcba13e.
fn escape_html_text(value: &str) -> Cow<'_, str> {
    let mut escaped = String::new();
    let mut last = 0;

    for (idx, ch) in value.char_indices() {
        let replacement = match ch {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            _ => continue,
        };

        if escaped.is_empty() {
            escaped.reserve(value.len() + 16);
        }

        escaped.push_str(&value[last..idx]);
        escaped.push_str(replacement);
        last = idx + ch.len_utf8();
    }

    if escaped.is_empty() {
        Cow::Borrowed(value)
    } else {
        escaped.push_str(&value[last..]);
        Cow::Owned(escaped)
    }
}

/// Simply creates a previewer.
pub async fn preview(
    config: PreviewConfig,
    conn: ControlPlaneTx,
    server: Arc<impl EditorServer>,
) -> Previewer {
    PreviewBuilder::new(config).build(conn, server).await
}

/// The previewer service.
pub struct Previewer {
    stop: Option<Box<dyn FnOnce() -> StopFuture + Send + Sync>>,
    data_plane_handle: Option<tokio::task::JoinHandle<()>>,
    data_plane_resources: Option<(DataPlane, Option<mpsc::Sender<()>>, mpsc::Receiver<()>)>,
    control_plane_handle: tokio::task::JoinHandle<()>,
}

impl Previewer {
    /// Sends stop requests to preview actors.
    pub async fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop().await;
        }
    }

    /// Joins all the previewer actors.
    ///
    /// Note: send stop request first.
    pub async fn join(mut self) {
        let data_plane_handle = self.data_plane_handle.take().expect("must bind data plane");
        let _ = tokio::join!(data_plane_handle, self.control_plane_handle);
    }

    /// Listens streams that accepting data plane messages.
    pub fn start_data_plane<
        C: futures::Sink<WsMessage, Error = reflexo_typst::Error>
            + futures::Stream<Item = Result<WsMessage, reflexo_typst::Error>>
            + Send
            + 'static,
        S: 'static,
        SFut: Future<Output = S> + Send + 'static,
    >(
        &mut self,
        mut streams: mpsc::UnboundedReceiver<SFut>,
        caster: impl Fn(S) -> Result<C, Error> + Send + Sync + Copy + 'static,
    ) {
        let idle_timeout = reflexo_typst::time::Duration::from_secs(5);
        let (conn_handler, shutdown_tx, mut shutdown_data_plane_rx) =
            self.data_plane_resources.take().unwrap();

        let recv = move |conn| {
            let h = conn_handler.clone();
            async move {
                let conn: C = caster(conn.await)?;
                tokio::pin!(conn);

                if h.enable_partial_rendering {
                    conn.send(WsMessage::Binary("partial-rendering,true".into()))
                        .await?;
                }
                if !h.invert_colors.is_empty() {
                    conn.send(WsMessage::Binary(
                        format!("invert-colors,{}", h.invert_colors).into(),
                    ))
                    .await?;
                }
                let actor::webview::Channels { svg } =
                    actor::webview::WebviewActor::<'_, C>::set_up_channels();
                let webview_actor = actor::webview::WebviewActor::new(
                    conn,
                    svg.1,
                    h.webview_tx.clone(),
                    h.webview_tx.subscribe(),
                    h.editor_tx.clone(),
                    h.renderer_tx.clone(),
                );
                // Each connection owns its subscriptions, including the outline
                // renderer which has no frame channel to signal a disconnect.
                let mut renderers = JoinSet::new();
                match h.format {
                    ExportTarget::Paged => {
                        let render_actor = actor::render::RenderActor::new(
                            h.renderer_tx.subscribe(),
                            h.doc_sender.clone(),
                            h.editor_tx.clone(),
                            svg.0,
                            h.webview_tx,
                        );
                        renderers.spawn(render_actor.run());
                        let outline_render_actor = actor::render::OutlineRenderActor::new(
                            h.renderer_tx.subscribe(),
                            h.doc_sender.clone(),
                            h.editor_tx.clone(),
                            h.span_interner,
                        );
                        renderers.spawn(outline_render_actor.run());
                    }
                    ExportTarget::Html => {
                        let html_render_actor = HtmlRenderActor::new(
                            h.renderer_tx.subscribe(),
                            h.doc_sender.clone(),
                            svg.0,
                        );
                        renderers.spawn(html_render_actor.run());
                    }
                    ExportTarget::Bundle => {
                        log::warn!("bundle export target is not supported by preview");
                    }
                }

                webview_actor.run().await
            }
        };

        let data_plane_handle = tokio::spawn(async move {
            // Dropping the set on shutdown cancels even idle connections.
            let mut connections = JoinSet::new();
            let mut shutdown_bell = tokio::time::interval(idle_timeout);
            loop {
                if shutdown_tx.is_some() {
                    shutdown_bell.reset();
                }
                tokio::select! {
                    _ = shutdown_data_plane_rx.recv() => {
                        log::info!("Data plane server shutdown");
                        return;
                    }
                    Some(stream) = streams.recv() => {
                        connections.spawn(recv(stream));
                    },
                    Some(result) = connections.join_next() => {
                        if let Some(result) = result.log_error("Preview connection task") {
                            result.log_error("Preview connection");
                        }
                    }
                    _ = shutdown_bell.tick(), if connections.is_empty() && shutdown_tx.is_some() => {
                        let shutdown_tx = shutdown_tx.expect("scheduled shutdown without shutdown_tx");
                        log::info!(
                            "Data plane server has been idle for {idle_timeout:?}, shutting down."
                        );
                        let _ = shutdown_tx.send(()).await;
                        log::info!("Data plane server shutdown");
                        return;
                    }
                }
            }
        });

        self.data_plane_handle = Some(data_plane_handle);
    }
}

type MpScChannel<T> = (mpsc::UnboundedSender<T>, mpsc::UnboundedReceiver<T>);
type BroadcastChannel<T> = (broadcast::Sender<T>, broadcast::Receiver<T>);

pub struct PreviewBuilder {
    config: PreviewConfig,
    shutdown_tx: Option<mpsc::Sender<()>>,
    renderer_mailbox: BroadcastChannel<RenderActorRequest>,
    editor_conn: MpScChannel<EditorActorRequest>,
    webview_conn: BroadcastChannel<WebviewActorRequest>,
    doc_sender: Arc<parking_lot::RwLock<Option<Arc<dyn CompileView>>>>,

    compile_watcher: OnceLock<Arc<CompileWatcher>>,
}

impl PreviewBuilder {
    pub fn new(config: PreviewConfig) -> Self {
        Self {
            config,
            shutdown_tx: None,
            renderer_mailbox: broadcast::channel(1024),
            editor_conn: mpsc::unbounded_channel(),
            webview_conn: broadcast::channel(32),
            doc_sender: Arc::new(parking_lot::RwLock::new(None)),
            compile_watcher: OnceLock::new(),
        }
    }

    pub fn with_shutdown_tx(mut self, shutdown_tx: mpsc::Sender<()>) -> Self {
        self.shutdown_tx = Some(shutdown_tx);
        self
    }

    pub fn compile_watcher(&self, task_id: String) -> &Arc<CompileWatcher> {
        self.compile_watcher.get_or_init(|| {
            Arc::new(CompileWatcher {
                task_id,
                when: self.config.refresh_style.clone(),
                doc_sender: self.doc_sender.clone(),
                editor_tx: self.editor_conn.0.clone(),
                render_tx: self.renderer_mailbox.0.clone(),
            })
        })
    }

    pub async fn build<T: EditorServer>(self, conn: ControlPlaneTx, server: Arc<T>) -> Previewer {
        let PreviewBuilder {
            config,
            shutdown_tx,
            renderer_mailbox,
            editor_conn: (editor_tx, editor_rx),
            webview_conn: (webview_tx, _),
            doc_sender,
            ..
        } = self;

        // Shared resource
        let span_interner = SpanInterner::new();
        let (shutdown_data_plane_tx, shutdown_data_plane_rx) = mpsc::channel(1);

        // Spawns the editor actor
        let editor_actor = EditorActor::new(
            server,
            editor_rx,
            conn,
            renderer_mailbox.0.clone(),
            webview_tx.clone(),
            span_interner.clone(),
        );
        let control_plane_handle = tokio::spawn(editor_actor.run());
        log::info!("Previewer: editor actor spawned");

        // Delayed data plane binding
        let data_plane = DataPlane {
            format: config.format,
            span_interner: span_interner.clone(),
            webview_tx: webview_tx.clone(),
            editor_tx: editor_tx.clone(),
            invert_colors: config.invert_colors,
            renderer_tx: renderer_mailbox.0.clone(),
            enable_partial_rendering: config.enable_partial_rendering,
            doc_sender,
        };

        Previewer {
            control_plane_handle,
            data_plane_handle: None,
            data_plane_resources: Some((data_plane, shutdown_tx, shutdown_data_plane_rx)),
            stop: Some(Box::new(move || {
                Box::pin(async move {
                    let _ = shutdown_data_plane_tx.send(()).await;
                    let _ = editor_tx.send(EditorActorRequest::Shutdown);
                })
            })),
        }
    }
}

#[derive(Debug)]
pub enum WsMessage {
    /// A text WebSocket message
    Text(String),
    /// A binary WebSocket message
    Binary(Bytes),
    /// A ping message
    Ping(Bytes),
    /// A pong message
    Pong(Bytes),
}

pub type SourceLocation = reflexo_typst::debug_loc::SourceLocation;

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use futures::{Sink, SinkExt, Stream};
    use reflexo_vec2svg::IncrSvgDocServer;
    use tinymist_std::typst::{TypstDocument, TypstPagedDocument};
    use tinymist_task::ExportTarget;
    use tokio::sync::{broadcast, mpsc};

    use super::{
        ControlPlaneTx, EditorServer, Error, PreviewBuilder, PreviewConfig, WsMessage,
        escape_html_text, protocol,
    };
    use crate::actor::webview::WebviewActor;

    // Reads from `incoming` (or stays pending when `None`) and fails writes to
    // induce a broken-pipe error on a half-closed socket.
    #[derive(Default)]
    struct TestSocket {
        incoming: Option<mpsc::UnboundedReceiver<WsMessage>>,
        writes: Vec<WsMessage>,
    }

    impl Stream for TestSocket {
        type Item = Result<WsMessage, Error>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            match self.incoming.as_mut() {
                Some(rx) => rx.poll_recv(cx).map(|msg| msg.map(Ok)),
                None => Poll::Pending,
            }
        }
    }

    impl Sink<WsMessage> for TestSocket {
        type Error = Error;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(mut self: Pin<&mut Self>, msg: WsMessage) -> Result<(), Error> {
            self.writes.push(msg);
            Err(tinymist_std::error_once!("broken pipe"))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn broken_pipe_stops_webview_before_next_frame() {
        let mut socket = TestSocket::default().sink_map_err(std::convert::identity);
        let (frames, incoming) = mpsc::unbounded_channel();
        let (tx, mailbox) = broadcast::channel(1);
        let actor = WebviewActor::new(
            Pin::new(&mut socket),
            incoming,
            tx,
            mailbox,
            mpsc::unbounded_channel().0,
            broadcast::channel(1).0,
        );

        frames.send(vec![1]).unwrap();
        frames.send(vec![2]).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(2), actor.run())
            .await
            .expect("webview actor did not stop after write error");
        assert!(result.is_err());
        assert!(matches!(
            socket.get_ref().writes.as_slice(),
            [WsMessage::Binary(frame)] if frame.as_ref() == [1]
        ));
        assert!(frames.is_closed());
    }

    async fn check_renderer_cleanup(format: ExportTarget, stop_with_open_socket: bool) {
        struct Editor;
        impl EditorServer for Editor {}

        let (control, _editor) = ControlPlaneTx::new(false);
        let builder = PreviewBuilder::new(PreviewConfig {
            format,
            ..Default::default()
        });
        let render = builder.renderer_mailbox.0.clone();
        let mut previewer = builder.build(control, Arc::new(Editor)).await;
        let (streams, incoming) = mpsc::unbounded_channel();
        previewer.start_data_plane(incoming, |rx| {
            Ok(TestSocket {
                incoming: Some(rx),
                ..Default::default()
            })
        });

        let expected_receivers = match format {
            ExportTarget::Paged => 2,
            ExportTarget::Html => 1,
            ExportTarget::Bundle => 0,
        };
        let cycles = if stop_with_open_socket { 1 } else { 2 };
        for _ in 0..cycles {
            let mut requests = render.subscribe();
            let (peer, rx) = mpsc::unbounded_channel();
            streams.send(std::future::ready(rx)).unwrap();
            peer.send(WsMessage::Text("current".into())).unwrap();
            let request = tokio::time::timeout(Duration::from_secs(2), requests.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(request.is_full_render());
            drop(requests);
            assert_eq!(render.receiver_count(), expected_receivers);

            if stop_with_open_socket {
                previewer.stop().await;
            } else {
                drop(peer);
            }
            tokio::time::timeout(Duration::from_secs(2), render.closed())
                .await
                .expect("disconnected renderers still subscribed");
        }
        previewer.stop().await;
        previewer.join().await;
    }

    #[tokio::test]
    async fn websocket_eof_releases_renderers_without_another_edit() {
        check_renderer_cleanup(ExportTarget::Paged, false).await;
        check_renderer_cleanup(ExportTarget::Html, false).await;
    }

    #[tokio::test]
    async fn stopping_preview_releases_connected_renderers() {
        check_renderer_cleanup(ExportTarget::Paged, true).await;
    }

    #[test]
    fn escapes_html_text_without_breaking_multibyte_code_points() {
        assert_eq!(escape_html_text("☃<>&"), "☃&lt;&gt;&amp;");
        assert_eq!(escape_html_text("plain text"), "plain text");
    }

    #[test]
    fn full_current_event_uses_new_prefix_after_incremental_render() {
        tinymist_tests::run_with_sources(
            "#set page(width: 1pt, height: 1pt, margin: 0pt)",
            |verse, _| {
                let world = verse.snapshot();
                let doc = typst::compile::<TypstPagedDocument>(&world)
                    .output
                    .expect("short preview fixture should compile");
                let document = TypstDocument::Paged(Arc::new(doc));
                let mut renderer = IncrSvgDocServer::default();

                let first = renderer.pack_delta(&document);
                assert!(
                    first.starts_with(protocol::DIFF_V1_PREFIX),
                    "initial preview update should be diff-v1"
                );

                let current = protocol::full_current_frame_from_delta(&first)
                    .expect("full current can be built from an initial incremental frame");
                assert!(
                    current.starts_with(protocol::NEW_PREFIX),
                    "full current preview update should use the new, prefix"
                );
                assert!(
                    current.len() > protocol::NEW_PREFIX.len(),
                    "full current frame should include a payload"
                );
            },
        );
    }
}

pub enum Location {
    Src(SourceLocation),
}

pub trait EditorServer: Send + Sync + 'static {
    fn update_memory_files(
        &self,
        _files: MemoryFiles,
        _reset_shadow: bool,
    ) -> impl Future<Output = Result<(), Error>> + Send {
        async { Ok(()) }
    }

    fn remove_memory_files(
        &self,
        _files: MemoryFilesShort,
    ) -> impl Future<Output = Result<(), Error>> + Send {
        async { Ok(()) }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DocToSrcJumpInfo {
    pub filepath: String,
    pub start: Option<(usize, usize)>, // row, column
    pub end: Option<(usize, usize)>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChangeCursorPositionRequest {
    filepath: PathBuf,
    line: u32,
    /// fixme: character is 0-based, UTF-16 code unit.
    /// We treat it as UTF-8 now.
    character: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResolveSourceLocRequest {
    pub filepath: PathBuf,
    pub line: u32,
    /// fixme: character is 0-based, UTF-16 code unit.
    /// We treat it as UTF-8 now.
    pub character: u32,
}

impl ResolveSourceLocRequest {
    pub fn to_byte_offset(&self, src: &typst::syntax::Source) -> Option<usize> {
        src.lines()
            .line_column_to_byte(self.line as usize, self.character as usize)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct MemoryFiles {
    pub files: HashMap<PathBuf, String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MemoryFilesShort {
    pub files: Vec<PathBuf>,
    // mtime: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewerWindowState {
    pub inner_width: u32,
    pub inner_height: u32,
    #[serde(default)]
    pub outer_x: Option<i32>,
    #[serde(default)]
    pub outer_y: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewerWindowStateMessage {
    pub schema_version: u32,
    pub window: ViewerWindowState,
}

pub trait CompileView: Send + Sync {
    /// Get the compiled document.
    fn doc(&self) -> Option<TypstDocument>;
    /// Get the compile status.
    fn status(&self) -> CompileStatus;

    /// Check if the view is by OnSaved event.
    fn is_on_saved(&self) -> bool;
    /// Check if the view is by entry update.
    fn is_by_entry_update(&self) -> bool;

    /// Resolve the source span offset.
    fn resolve_source_span(&self, _by: Location) -> Option<SourceSpanOffset> {
        None
    }

    /// Resolve a physical location in the document.
    fn resolve_frame_loc(
        &self,
        _pos: &DocumentPosition,
    ) -> Option<(SourceSpanOffset, SourceSpanOffset)> {
        None
    }

    /// Resolve the document position.
    fn resolve_document_position(&self, _by: Location) -> Vec<PagedPosition> {
        vec![]
    }

    /// Resolve the span with an optional offset.
    fn resolve_span(&self, _s: Span, _offset: Option<usize>) -> Option<DocToSrcJumpInfo> {
        None
    }
}

pub struct CompileWatcher {
    task_id: String,
    when: TaskWhen,
    doc_sender: Arc<parking_lot::RwLock<Option<Arc<dyn CompileView>>>>,
    editor_tx: mpsc::UnboundedSender<EditorActorRequest>,
    render_tx: broadcast::Sender<RenderActorRequest>,
}

impl CompileWatcher {
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    pub fn status(&self, status: CompileStatus) {
        let _ = self
            .editor_tx
            .send(EditorActorRequest::CompileStatus(status));
    }

    pub fn notify_compile(&self, view: Arc<dyn CompileView>) {
        log::info!(
            "Preview({:?}): received notification: signal({:?}, {:?}), when {:?}",
            self.task_id,
            view.is_by_entry_update(),
            view.is_on_saved(),
            self.when
        );
        if !view.is_by_entry_update()
            && (matches!(self.when, TaskWhen::OnSave) && !view.is_on_saved())
        {
            return;
        }

        let status = view.status();
        match status {
            CompileStatus::CompileSuccess => {
                // it is ok to ignore the error here
                *self.doc_sender.write() = Some(view);

                // todo: is it right that ignore zero broadcast receiver?
                let _ = self.render_tx.send(RenderActorRequest::RenderIncremental);
                let _ = self.editor_tx.send(EditorActorRequest::CompileStatus(
                    CompileStatus::CompileSuccess,
                ));
            }
            CompileStatus::Compiling | CompileStatus::CompileError => {
                let _ = self
                    .editor_tx
                    .send(EditorActorRequest::CompileStatus(status));
            }
        }
    }
}

#[derive(Clone)]
struct DataPlane {
    format: ExportTarget,
    span_interner: SpanInterner,
    webview_tx: broadcast::Sender<WebviewActorRequest>,
    editor_tx: mpsc::UnboundedSender<EditorActorRequest>,
    enable_partial_rendering: bool,
    invert_colors: String,
    renderer_tx: broadcast::Sender<RenderActorRequest>,
    doc_sender: Arc<parking_lot::RwLock<Option<Arc<dyn CompileView>>>>,
}

/// The invert colors for the preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewInvertColors {
    /// Inverts all elements.
    Enum(PreviewInvertColor),
    /// Inverts colors per element kinds.
    Object(PreviewInvertColorObject),
}

impl Default for PreviewInvertColors {
    fn default() -> Self {
        PreviewInvertColors::Enum(PreviewInvertColor::Never)
    }
}

impl serde::Serialize for PreviewInvertColors {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            PreviewInvertColors::Enum(color) => color.serialize(serializer),
            PreviewInvertColors::Object(obj) => obj.serialize(serializer),
        }
    }
}

impl<'de> serde::Deserialize<'de> for PreviewInvertColors {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = PreviewInvertColors;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a string or an object with image and rest fields")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(PreviewInvertColors::Enum(Deserialize::deserialize(
                    serde::de::value::StrDeserializer::new(v),
                )?))
            }

            fn visit_map<M>(self, map: M) -> Result<Self::Value, M::Error>
            where
                M: serde::de::MapAccess<'de>,
            {
                Ok(PreviewInvertColors::Object(Deserialize::deserialize(
                    serde::de::value::MapAccessDeserializer::new(map),
                )?))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// The ways of inverting colors in the preview.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PreviewInvertColor {
    /// Never inverts colors.
    #[default]
    Never,
    /// Inverts colors automatically based on the color theme.
    Auto,
    /// Always inverts colors.
    Always,
}

/// The invert colors for the preview, which can be applied to images and other
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreviewInvertColorObject {
    /// The invert color mode about images.
    #[serde(default)]
    pub image: PreviewInvertColor,
    /// The invert color mode about rest elements.
    #[serde(default)]
    pub rest: PreviewInvertColor,
}
