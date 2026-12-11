use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{self, Event as CrosstermEvent, KeyEvent};
use futures::StreamExt;
use tokio::sync::{mpsc, Notify};
use tokio_tungstenite::tungstenite::Message as WsMessage;

pub enum AppEvent {
    Key(KeyEvent),
    InputError(String),
    Tick,
    LoginCompleted {
        device_code: String,
        result: Result<crate::client::AuthStatus, String>,
    },
}

pub fn start_event_loop(
    tick_rate: Duration,
) -> Result<(
    mpsc::Sender<AppEvent>,
    mpsc::Receiver<AppEvent>,
    Arc<Notify>,
)> {
    let (tx, rx) = mpsc::channel(64);
    let refresh = Arc::new(Notify::new());

    let key_tx = tx.clone();
    tokio::task::spawn_blocking(move || {
        while !key_tx.is_closed() {
            let input = match event::poll(tick_rate.min(Duration::from_millis(250))) {
                Ok(true) => event::read(),
                Ok(false) => continue,
                Err(error) => Err(error),
            };
            match input {
                Ok(CrosstermEvent::Key(key)) => {
                    if key_tx.blocking_send(AppEvent::Key(key)).is_err() {
                        break;
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    let _ = key_tx.blocking_send(AppEvent::InputError(error.to_string()));
                    break;
                }
            }
        }
    });

    let tick_tx = tx.clone();
    let tick_refresh = refresh.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tick_rate);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = tick_tx.closed() => break,
                _ = interval.tick() => tick_refresh.notify_one(),
            }
        }
    });

    Ok((tx, rx, refresh))
}

/// Refresh notifications coalesce into one permit rather than queueing snapshots.
pub fn start_ws_forwarding<S>(
    tx: mpsc::Sender<AppEvent>,
    refresh: Arc<Notify>,
    mut ws_read: futures::stream::SplitStream<tokio_tungstenite::WebSocketStream<S>>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tx.closed() => break,
                message = ws_read.next() => match message {
                    Some(Ok(WsMessage::Text(_))) => refresh.notify_one(),
                    Some(Ok(_)) => {}
                    _ => break,
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn repeated_refresh_signals_coalesce() {
        let refresh = Notify::new();
        for _ in 0..1000 {
            refresh.notify_one();
        }
        tokio::time::timeout(Duration::from_millis(50), refresh.notified())
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), refresh.notified())
                .await
                .is_err()
        );
    }
}
