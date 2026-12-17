// Copyright 2026 rogg Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The server loop's own thread. One op can take seconds with a large table.
//! On a runtime worker that would stall the sockets and timers of every peer.

use super::Error;
use std::future::Future;
use std::thread::{Builder, JoinHandle};
use tokio::runtime::Handle;
use tokio::sync::oneshot;

/// A future running on its own thread. Dropping this stops it.
pub(super) struct ServerThread {
    stop: Option<oneshot::Sender<()>>,
    finished: oneshot::Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl ServerThread {
    /// Run `future` on a new thread. Its sockets, timers and spawned tasks
    /// stay on the current runtime.
    pub(super) fn spawn<F>(future: F) -> Result<Self, Error>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let runtime = Handle::current();
        let (stop, stopped) = oneshot::channel();
        let (finished_tx, finished) = oneshot::channel();
        let thread = Builder::new()
            .name("bgp-server".into())
            .spawn(move || {
                runtime.block_on(async move {
                    tokio::select! {
                        biased;
                        _ = stopped => {}
                        _ = future => {}
                    }
                });
                let _ = finished_tx.send(());
            })
            .map_err(|e| Error::Internal(format!("failed to start server thread: {}", e)))?;
        Ok(Self {
            stop: Some(stop),
            finished,
            thread: Some(thread),
        })
    }

    /// Wait for the future to finish.
    pub(super) async fn finished(mut self) {
        let _ = (&mut self.finished).await;
    }
}

impl Drop for ServerThread {
    fn drop(&mut self) {
        drop(self.stop.take());
        // Wait, so the listener is closed once this returns.
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::pending;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::runtime::Builder as RuntimeBuilder;
    use tokio::time::sleep;

    #[test]
    fn test_server_thread_stops() {
        // (name, worker threads, whether the future finishes by itself)
        let tests = [
            ("finishes, current thread", 0, true),
            ("finishes, multi thread", 2, true),
            ("runtime dropped, current thread", 0, false),
            ("runtime dropped, multi thread", 2, false),
        ];
        for (name, workers, finishes) in tests {
            let runtime = match workers {
                0 => RuntimeBuilder::new_current_thread().enable_all().build(),
                _ => RuntimeBuilder::new_multi_thread()
                    .worker_threads(workers)
                    .enable_all()
                    .build(),
            }
            .unwrap();
            let alive = Arc::new(());
            let held = alive.clone();
            let future = async move {
                let _held = held;
                sleep(Duration::from_millis(10)).await;
                if !finishes {
                    pending::<()>().await;
                }
            };
            runtime.block_on(async {
                let server = ServerThread::spawn(future).unwrap();
                let task = tokio::spawn(server.finished());
                if finishes {
                    task.await.unwrap();
                }
            });
            drop(runtime);
            assert_eq!(Arc::strong_count(&alive), 1, "{name}: still running");
        }
    }
}
