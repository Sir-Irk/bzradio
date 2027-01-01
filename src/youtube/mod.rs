//! HTTP policy for catalog adapters. No provider selection or audio state.
//! Keep one client and lend an operation to all the reads for one command.
mod api;
mod budget;
mod error;
mod playlist;
pub(crate) use api::DataApi;
#[cfg(test)]
pub(crate) mod tests;

pub(crate) use error::Error;
use reqwest::{Response, StatusCode, header::RETRY_AFTER};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::Semaphore,
    time::{self, Instant},
};
use url::Url;

const ACTIVE: usize = 2;
const OUTSTANDING: usize = 8; // includes active, waiting and backing off
const MAX_BODY: usize = 512 * 1024;
const MAX_PAGES: usize = 64;
const INTERACTIVE: Duration = Duration::from_secs(5);
const REFRESH: Duration = Duration::from_secs(90);
const READ_TIMEOUT: Duration = Duration::from_secs(2);

type Result<T> = std::result::Result<T, Error>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Page<Row> {
    pub items: Vec<Row>,
    #[serde(default, deserialize_with = "present")]
    pub next_page_token: Option<String>,
    page_info: Option<Named<PageInfo>>,
    // Reject a success envelope carrying an error, even if it has items.
    error: Option<serde::de::IgnoredAny>,
}

// An explicit null token is not proof of a terminal page.
fn present<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    total_results: usize,
}

// Struct derives also accept positional arrays. Require objects at each
// identity-bearing level, preserving Serde's duplicate-field checks.
struct Named<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Named<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Object<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Object<T> {
            type Value = Named<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a named object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Named)
            }
        }
        d.deserialize_map(Object(std::marker::PhantomData))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Lookup,
    Search,
    Refresh,
}

pub(crate) struct Client<T = reqwest::Client> {
    transport: T,
    outstanding: Semaphore,
    active: Semaphore,
    cooldown: Mutex<(Instant, Duration)>,
}

pub(crate) trait Transport {
    fn send(&self, url: &Url) -> impl Future<Output = Result<Response>> + Send;

    fn backoff(&self) -> Duration {
        Duration::from_millis(rand::random_range(100..=250))
    }
}

impl Transport for reqwest::Client {
    async fn send(&self, url: &Url) -> Result<Response> {
        #[cfg(test)]
        if url.host_str() != Some("127.0.0.1") {
            return Err(Error::Rejected);
        }
        self.get(url.clone()).send().await.map_err(Error::transport)
    }
}

impl Client {
    pub(crate) fn new() -> Result<Self> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .https_only(!cfg!(test))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .pool_max_idle_per_host(ACTIVE)
            .read_timeout(READ_TIMEOUT)
            .build()
            .map_err(Error::transport)?;
        Ok(Self::with_transport(http))
    }
}

impl<T: Transport> Client<T> {
    fn with_transport(transport: T) -> Self {
        Self {
            transport,
            outstanding: Semaphore::new(OUTSTANDING),
            active: Semaphore::new(ACTIVE),
            cooldown: Mutex::new((Instant::now(), Duration::ZERO)),
        }
    }

    pub(crate) async fn run<R>(
        &self,
        kind: Kind,
        work: impl AsyncFnOnce(&Operation<'_, T>) -> Result<R>,
    ) -> Result<R> {
        let (limit, pages) = match kind {
            Kind::Lookup | Kind::Search => (INTERACTIVE, 2),
            Kind::Refresh => (REFRESH, MAX_PAGES),
        };
        let op = Operation {
            client: self,
            deadline: Instant::now() + limit,
            pages: AtomicUsize::new(0),
            kind,
            page_limit: pages,
            retry: AtomicBool::new(!matches!(kind, Kind::Search)),
        };
        let result = time::timeout_at(op.deadline, work(&op))
            .await
            .map_err(|_| Error::Deadline)?;
        op.check_deadline()?;
        result
    }

    // Both branches are owned by this future. Failure or worker shutdown
    // drops the other branch, including any pending socket read or permit.
    pub(crate) async fn refresh<A, B>(
        &self,
        music: impl AsyncFnOnce(&Operation<'_, T>) -> Result<A>,
        spots: impl AsyncFnOnce(&Operation<'_, T>) -> Result<B>,
    ) -> Result<(A, B)> {
        self.run(Kind::Refresh, async |op| {
            tokio::try_join!(music(op), spots(op))
        })
        .await
    }

    fn cool_down(&self, wait: Duration) {
        let mut current = self.cooldown.lock().unwrap();
        if wait > current.1.saturating_sub(current.0.elapsed()) {
            *current = (Instant::now(), wait);
        }
    }

    async fn wait_for_rate_limit(&self, deadline: Instant) -> Result<()> {
        loop {
            let (since, delay) = *self.cooldown.lock().unwrap();
            let remaining = delay.saturating_sub(since.elapsed());
            if remaining.is_zero() {
                return Ok(());
            }
            if remaining >= deadline.saturating_duration_since(Instant::now()) {
                return Err(Error::Throttled);
            }
            time::sleep(remaining).await;
        }
    }
}

pub(crate) struct Operation<'a, T> {
    client: &'a Client<T>,
    deadline: Instant,
    pages: AtomicUsize,
    kind: Kind,
    page_limit: usize,
    retry: AtomicBool,
}

impl<T: Transport> Operation<'_, T> {
    fn check_deadline(&self) -> Result<()> {
        if Instant::now() >= self.deadline {
            return Err(Error::Deadline);
        }
        Ok(())
    }

    pub(crate) async fn page<Row: DeserializeOwned>(&self, url: &Url) -> Result<Page<Row>> {
        self.page_with(url, || async { Ok(()) }).await
    }

    // The hook runs on every actual attempt, after queueing and cooldown.
    // A metered hook checks the deadline again after any asynchronous work.
    async fn page_with<Row: DeserializeOwned, F: Future<Output = Result<()>>>(
        &self,
        url: &Url,
        dispatch: impl Fn() -> F,
    ) -> Result<Page<Row>> {
        if self.pages.fetch_add(1, Ordering::Relaxed) >= self.page_limit {
            return Err(Error::PageLimit);
        }
        let _ticket = self
            .client
            .outstanding
            .try_acquire()
            .map_err(|_| Error::Busy)?;
        match self.attempt(url, &dispatch).await {
            Err(Error::ReadTimeout | Error::Server)
                if self.retry.swap(false, Ordering::Relaxed) =>
            {
                time::sleep(self.client.transport.backoff()).await;
                self.attempt(url, &dispatch).await
            }
            result => result,
        }
    }

    async fn attempt<Row: DeserializeOwned, F: Future<Output = Result<()>>>(
        &self,
        url: &Url,
        dispatch: &impl Fn() -> F,
    ) -> Result<Page<Row>> {
        let client = self.client;
        let _slot = client.active.acquire().await.map_err(|_| Error::Busy)?;
        client.wait_for_rate_limit(self.deadline).await?;
        // timeout_at polls the inner future first, including after a long
        // scheduling delay. Never issue a late request on that last poll.
        self.check_deadline()?;
        dispatch().await?;
        let mut response = client.transport.send(url).await?;
        let status = response.status();
        let body = read_body(&mut response).await;
        if status != StatusCode::OK {
            let error = error::classify(status, body.as_deref());
            // Daily exhaustion applies to one quota bucket. It must not
            // impose a shared Retry-After on otherwise healthy reads.
            if error != Error::Quota
                && (status.is_server_error() || matches!(status.as_u16(), 403 | 429))
                && let Some(value) = response.headers().get(RETRY_AFTER)
            {
                client.cool_down(error::retry_after(value));
            } else if error == Error::Throttled {
                client.cool_down(Duration::from_secs(1));
            }
            return Err(error);
        }
        let page: Page<Row> = decode_object(&body?)?;
        if page.error.is_some() {
            return Err(Error::Malformed);
        }
        Ok(page)
    }
}

fn decode_object<T: DeserializeOwned>(data: &[u8]) -> Result<T> {
    // Serde also accepts positional arrays for structs. A catalog
    // envelope must name its fields, especially the list of items.
    if !data.trim_ascii_start().starts_with(b"{") {
        return Err(Error::Malformed);
    }
    serde_json::from_slice(data).map_err(|_| Error::Malformed)
}

async fn read_body(response: &mut Response) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|n| n > MAX_BODY as u64)
    {
        return Err(Error::TooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(Error::transport)? {
        if chunk.len() > MAX_BODY - body.len() {
            return Err(Error::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
