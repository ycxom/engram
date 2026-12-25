use std::{
    collections::HashMap,
    convert::Infallible,
    future::ready,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Query, State},
    http::StatusCode,
    response::{
        Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use rmcp::{
    RoleServer, ServiceExt,
    model::{ClientJsonRpcMessage, ServerJsonRpcMessage},
    transport::Transport,
};
use tokio::{sync::mpsc, time};
use tokio_stream::{Stream, StreamExt, once, wrappers::ReceiverStream};
use uuid::Uuid;

use crate::tools::MemoryTools;

const MAX_SESSIONS: usize = 64;
const QUEUE_CAPACITY: usize = 16;
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);
const SESSION_LIFETIME: Duration = Duration::from_secs(60 * 60);
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);

pub(crate) type Sessions = Arc<Mutex<HashMap<Uuid, mpsc::Sender<ClientJsonRpcMessage>>>>;
type EventSender = mpsc::Sender<Result<Event, Infallible>>;

#[derive(Clone)]
struct LegacyState {
    service: MemoryTools,
    sessions: Sessions,
}

struct Session {
    id: Uuid,
    sessions: Sessions,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.sessions.lock().unwrap().remove(&self.id);
    }
}

pub fn routes(service: MemoryTools, body_bytes: usize, sessions: Sessions) -> Router {
    Router::new()
        .route("/sse", get(connect))
        .route(
            "/messages",
            post(receive_message).layer(DefaultBodyLimit::max(body_bytes)),
        )
        .with_state(LegacyState { service, sessions })
}

async fn connect(
    State(state): State<LegacyState>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, StatusCode> {
    let id = Uuid::new_v4();
    let (client_tx, client_rx) = mpsc::channel(QUEUE_CAPACITY);
    let (event_tx, event_rx) = mpsc::channel(QUEUE_CAPACITY);

    {
        let mut sessions = state.sessions.lock().unwrap();
        if sessions.len() >= MAX_SESSIONS {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        sessions.insert(id, client_tx);
    }

    let session = Session {
        id,
        sessions: state.sessions,
    };
    tokio::spawn(async move {
        let transport = LegacyTransport {
            inbound: client_rx,
            outbound: Some(event_tx.clone()),
        };
        let serve = async {
            if let Ok(Ok(running)) =
                time::timeout(INITIALIZE_TIMEOUT, state.service.serve(transport)).await
            {
                let _ = running.waiting().await;
            }
        };
        tokio::select! {
            _ = serve => {},
            _ = event_tx.closed() => {},
            _ = time::sleep(SESSION_LIFETIME) => {},
        }
        drop(session);
    });

    let endpoint = Event::default()
        .event("endpoint")
        .data(format!("/messages?session_id={id}"));
    let events = once(Ok(endpoint)).chain(ReceiverStream::new(event_rx));
    Ok(Sse::new(events).keep_alive(KeepAlive::new().interval(KEEP_ALIVE_INTERVAL)))
}

#[derive(serde::Deserialize)]
struct SessionQuery {
    session_id: String,
}

async fn receive_message(
    State(state): State<LegacyState>,
    Query(query): Query<SessionQuery>,
    Json(message): Json<ClientJsonRpcMessage>,
) -> StatusCode {
    let Ok(id) = Uuid::parse_str(&query.session_id) else {
        return StatusCode::BAD_REQUEST;
    };

    let sessions = state.sessions.lock().unwrap();
    let Some(inbound) = sessions.get(&id) else {
        return StatusCode::NOT_FOUND;
    };
    match inbound.try_send(message) {
        Ok(()) => StatusCode::ACCEPTED,
        Err(mpsc::error::TrySendError::Full(_)) => StatusCode::TOO_MANY_REQUESTS,
        Err(mpsc::error::TrySendError::Closed(_)) => StatusCode::NOT_FOUND,
    }
}

struct LegacyTransport {
    inbound: mpsc::Receiver<ClientJsonRpcMessage>,
    outbound: Option<EventSender>,
}

impl LegacyTransport {
    fn send_event(&mut self, message: ServerJsonRpcMessage) -> io::Result<()> {
        let outbound = self.outbound.as_ref().ok_or(io::ErrorKind::BrokenPipe)?;
        let event = Event::default()
            .event("message")
            .data(serde_json::to_string(&message)?);

        // rmcp can send concurrently. Close a stalled session instead of
        // accumulating pending sends behind its bounded outbound queue.
        if let Err(error) = outbound.try_send(Ok(event)) {
            self.outbound.take();
            self.inbound.close();
            return Err(io::Error::other(error));
        }
        Ok(())
    }
}

impl Transport<RoleServer> for LegacyTransport {
    type Error = io::Error;

    fn send(
        &mut self,
        message: ServerJsonRpcMessage,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static {
        ready(self.send_event(message))
    }

    async fn receive(&mut self) -> Option<ClientJsonRpcMessage> {
        self.outbound.as_ref()?;
        self.inbound.recv().await
    }

    async fn close(&mut self) -> io::Result<()> {
        self.inbound.close();
        self.outbound.take();
        Ok(())
    }
}
