// Copyright 2026 AsahiArt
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

use std::future::Future;
use std::sync::LazyLock;

use tokio::runtime::Runtime;

use crate::error::TransportError;

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("luvia-ssh")
        .worker_threads(2)
        .build()
        .expect("luvia ssh tokio runtime")
});

pub fn runtime() -> &'static Runtime {
    &RUNTIME
}

struct AbortOnDrop<T> {
    handle: Option<tokio::task::JoinHandle<T>>,
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// Run `fut` on the SSH runtime. Dropping the returned future aborts the task
/// so a cancelled candidate cannot leave a live session behind.
pub async fn spawn_on_runtime<F, T>(fut: F) -> Result<T, TransportError>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let mut guard = AbortOnDrop {
        handle: Some(runtime().spawn(fut)),
    };
    let joined = guard.handle.as_mut().expect("ssh task").await;
    guard.handle.take();
    joined.map_err(|join| {
        if join.is_cancelled() {
            TransportError::disconnected("cancelled")
        } else {
            TransportError::io("internal ssh task failed")
        }
    })
}

pub fn spawn_background<F>(fut: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    drop(runtime().spawn(fut));
}

/// Caller timeout must be non-zero and at most [max_ms]. The cap is the
/// bound; a dropped future still aborts the SSH task.
pub(crate) fn bounded_timeout(
    timeout_ms: u32,
    max_ms: u32,
) -> Result<std::time::Duration, TransportError> {
    if timeout_ms == 0 || timeout_ms > max_ms {
        return Err(TransportError::io("timeout out of range"));
    }
    Ok(std::time::Duration::from_millis(u64::from(timeout_ms)))
}
