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
pub fn start_ws_forwarding(
    tx: mpsc::Sender<AppEvent>,
    refresh: Arc<Notify>,
    client: crate::client::DaemonClient,
) {
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(1);
        loop {
            let connection = tokio::select! {
                _ = tx.closed() => return,
                result = tokio::time::timeout(Duration::from_secs(8), client.connect_events()) => result,
            };
            if let Ok(Ok(mut ws_read)) = connection {
                refresh.notify_one();
                let connected_at = tokio::time::Instant::now();
                loop {
                    tokio::select! {
                        _ = tx.closed() => return,
                        message = ws_read.next() => match message {
                            Some(Ok(WsMessage::Text(_))) => refresh.notify_one(),
                            Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => break,
                            Some(Ok(_)) => {}
                        }
                    }
                }
                if connected_at.elapsed() >= Duration::from_secs(30) {
                    backoff = Duration::from_secs(1);
                }
            }
            tokio::select! {
                _ = tx.closed() => return,
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = next_backoff(backoff);
        }
    });
}

fn next_backoff(current: Duration) -> Duration {
    (current * 2).min(Duration::from_secs(30))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_backoff_is_bounded() {
        assert_eq!(next_backoff(Duration::from_secs(1)), Duration::from_secs(2));
        assert_eq!(next_backoff(Duration::from_secs(16)), Duration::from_secs(30));
        assert_eq!(next_backoff(Duration::from_secs(30)), Duration::from_secs(30));
    }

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
