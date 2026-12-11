use crate::runner::LogEntry;
use crate::server::AppState;
use axum::{
    extract::{Path, State},
    response::sse::{Event, Sse},
    Json,
};
use futures::stream::Stream;
use serde::Serialize;
use std::io;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

pub(crate) fn log_event_stream<T, F>(
    rx: tokio::sync::broadcast::Receiver<T>,
    include: F,
) -> impl Stream<Item = Result<Event, io::Error>>
where
    T: Clone + Send + Serialize + 'static,
    F: Fn(&T) -> bool + Send + 'static,
{
    BroadcastStream::new(rx).filter_map(move |entry| match entry {
        Ok(log) if include(&log) => Some(
            serde_json::to_string(&log)
                .map(|json| Event::default().data(json))
                .map_err(io::Error::other),
        ),
        Ok(_) => None,
        Err(error) => {
            tracing::debug!(%error, "Log subscriber lagged; stream must reconnect");
            Some(Err(io::Error::other(error)))
        }
    })
}

pub async fn stream_logs(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Sse<impl Stream<Item = Result<Event, io::Error>>> {
    let stream = log_event_stream(state.runner_manager.subscribe_logs(), move |log| {
        log.runner_id == id
    });
    Sse::new(futures::StreamExt::take_until(
        stream,
        state.shutdown.cancelled_owned(),
    ))
}

pub async fn recent_logs(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Json<Vec<LogEntry>> {
    let logs = state.runner_manager.get_recent_logs(&id).await;
    Json(logs)
}

#[cfg(test)]
mod tests {
    use crate::server::{create_router, AppState};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    #[tokio::test]
    async fn lagged_log_stream_reports_error_instead_of_silently_skipping() {
        let (tx, rx) = tokio::sync::broadcast::channel(1);
        let mut stream = Box::pin(super::log_event_stream(rx, |_: &u32| true));
        tx.send(1).unwrap();
        tx.send(2).unwrap();
        let event = futures::StreamExt::next(&mut stream).await.unwrap();
        assert!(event.is_err());
    }

    #[tokio::test]
    async fn log_stream_filters_unrelated_entries() {
        let (tx, rx) = tokio::sync::broadcast::channel(4);
        let mut stream = Box::pin(super::log_event_stream(rx, |value: &u32| *value == 2));
        tx.send(1).unwrap();
        tx.send(2).unwrap();
        drop(tx);
        assert!(futures::StreamExt::next(&mut stream).await.unwrap().is_ok());
        assert!(futures::StreamExt::next(&mut stream).await.is_none());
    }

    #[tokio::test]
    async fn test_stream_logs_returns_200() {
        let state = AppState::new_test();
        let app = create_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/runners/test-id/logs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_recent_logs_returns_200_with_empty_array_for_unknown_runner() {
        let state = AppState::new_test();
        let app = create_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/runners/unknown-runner-id/logs/recent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json, serde_json::json!([]));
    }
}
