use std::collections::HashMap;
use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bento_types::{Arch, Checksum, Image, ImageVersion};
use reqwest::{Request, Response, StatusCode};
use sha2::{Digest, Sha256};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

use crate::{DB, Doer, DynError, RunError, Runner};

pub(crate) fn checksum_of(content: &str) -> Checksum {
    Checksum::from_digest(&Sha256::digest(content.as_bytes()).into())
}

pub(crate) fn version(image_name: &str, arch: Arch, checksum: Checksum) -> ImageVersion {
    ImageVersion {
        checksum,
        image_name: image_name.into(),
        arch,
        size: 1,
        virtual_size: None,
        fetched_at: time::OffsetDateTime::UNIX_EPOCH,
    }
}

/// An in-memory database for one machine.
#[derive(Clone, Default)]
pub(crate) struct FakeDb(Arc<Mutex<FakeDbState>>);

#[derive(Default)]
struct FakeDbState {
    images: Vec<Image>,
    held: HashMap<Checksum, (ImageVersion, bool)>,
    in_use: Vec<Checksum>,
    recorded: Vec<(ImageVersion, bool)>,
    released: Vec<Checksum>,
    fail_record: bool,
}

impl FakeDb {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_images(&self, images: Vec<Image>) {
        self.0.lock().expect("db").images = images;
    }

    /// The machine already holds `version`.
    pub(crate) fn hold(&self, version: ImageVersion, current: bool) {
        self.0
            .lock()
            .expect("db")
            .held
            .insert(version.checksum.clone(), (version, current));
    }

    /// An instance on this machine is backed by `checksum`.
    pub(crate) fn set_in_use(&self, checksum: &Checksum) {
        self.0.lock().expect("db").in_use.push(checksum.clone());
    }

    pub(crate) fn recorded(&self) -> Vec<(ImageVersion, bool)> {
        self.0.lock().expect("db").recorded.clone()
    }

    pub(crate) fn released(&self) -> Vec<Checksum> {
        self.0.lock().expect("db").released.clone()
    }

    pub(crate) fn current_checksum(&self, image_name: &str) -> Option<Checksum> {
        let state = self.0.lock().expect("db");
        state
            .held
            .values()
            .find(|(version, current)| *current && version.image_name == image_name)
            .map(|(version, _)| version.checksum.clone())
    }

    pub(crate) fn fail_record(&self, fail: bool) {
        self.0.lock().expect("db").fail_record = fail;
    }
}

#[async_trait]
impl DB for FakeDb {
    async fn images(&self) -> std::result::Result<Vec<Image>, DynError> {
        Ok(self.0.lock().expect("db").images.clone())
    }

    async fn current(
        &self,
        image_name: &str,
    ) -> std::result::Result<Option<ImageVersion>, DynError> {
        Ok(self
            .0
            .lock()
            .expect("db")
            .held
            .values()
            .find(|(version, current)| *current && version.image_name == image_name)
            .map(|(version, _)| version.clone()))
    }

    async fn record(
        &self,
        version: ImageVersion,
        current: bool,
    ) -> std::result::Result<(), DynError> {
        let mut state = self.0.lock().expect("db");
        if state.fail_record {
            return Err(io::Error::other("injected record failure").into());
        }
        if current {
            for (held, held_current) in state.held.values_mut() {
                if held.image_name == version.image_name {
                    *held_current = false;
                }
            }
        }
        let was_current = state
            .held
            .get(&version.checksum)
            .is_some_and(|(_, held_current)| *held_current);
        state.held.insert(
            version.checksum.clone(),
            (version.clone(), current || was_current),
        );
        state.recorded.push((version, current));
        Ok(())
    }

    async fn unused(&self) -> std::result::Result<Vec<ImageVersion>, DynError> {
        let state = self.0.lock().expect("db");
        Ok(state
            .held
            .values()
            .filter(|(version, current)| !current && !state.in_use.contains(&version.checksum))
            .map(|(version, _)| version.clone())
            .collect())
    }

    async fn release(&self, checksum: &Checksum) -> std::result::Result<(), DynError> {
        let mut state = self.0.lock().expect("db");
        state.held.remove(checksum);
        state.released.push(checksum.clone());
        Ok(())
    }
}

pub(crate) struct FakeResponse {
    status: StatusCode,
    body: String,
}

impl FakeResponse {
    pub(crate) fn ok(body: &str) -> Self {
        Self {
            status: StatusCode::OK,
            body: body.to_owned(),
        }
    }

    pub(crate) fn status(status: u16) -> Self {
        Self {
            status: StatusCode::from_u16(status).expect("valid status"),
            body: String::new(),
        }
    }

    fn into_response(self) -> Response {
        http::Response::builder()
            .status(self.status)
            .body(self.body)
            .expect("fake response")
            .into()
    }
}

type Callback =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = crate::Result<()>> + Send>> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct FakeClient {
    responses: Arc<Mutex<HashMap<String, FakeResponse>>>,
    callback: Option<Callback>,
}

impl FakeClient {
    pub(crate) fn new(responses: HashMap<String, FakeResponse>) -> Self {
        Self {
            responses: Arc::new(Mutex::new(responses)),
            callback: None,
        }
    }

    pub(crate) fn with_response(url: &str, response: FakeResponse) -> Self {
        Self::new(HashMap::from([(url.to_owned(), response)]))
    }

    pub(crate) fn with_callback<F, Fut>(url: &str, response: FakeResponse, callback: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = crate::Result<()>> + Send + 'static,
    {
        Self {
            responses: Arc::new(Mutex::new(HashMap::from([(url.to_owned(), response)]))),
            callback: Some(Arc::new(move || Box::pin(callback()))),
        }
    }
}

#[async_trait]
impl Doer for FakeClient {
    async fn do_request(&self, request: Request) -> std::result::Result<Response, DynError> {
        if let Some(callback) = &self.callback {
            callback()
                .await
                .map_err(|error| -> DynError { Box::new(error) })?;
        }
        let response = self
            .responses
            .lock()
            .expect("responses")
            .remove(request.url().as_str())
            .unwrap_or_else(|| FakeResponse::status(404));
        Ok(response.into_response())
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeRunner(Arc<Mutex<FakeRunnerState>>);

#[derive(Default)]
struct FakeRunnerState {
    calls: Vec<Vec<String>>,
    failure: Option<(usize, RunError)>,
    output: Vec<u8>,
}

impl FakeRunner {
    /// A runner that answers every command with `output`.
    pub(crate) fn with_output(output: &[u8]) -> Self {
        Self(Arc::new(Mutex::new(FakeRunnerState {
            output: output.to_vec(),
            ..FakeRunnerState::default()
        })))
    }

    pub(crate) fn failing(index: usize, error: RunError) -> Self {
        Self(Arc::new(Mutex::new(FakeRunnerState {
            failure: Some((index, error)),
            ..FakeRunnerState::default()
        })))
    }

    pub(crate) fn calls(&self) -> Vec<Vec<String>> {
        self.0.lock().expect("runner").calls.clone()
    }
}

#[async_trait]
impl Runner for FakeRunner {
    async fn run(&self, name: &str, args: &[OsString]) -> std::result::Result<Vec<u8>, RunError> {
        let mut state = self.0.lock().expect("runner");
        let mut call = vec![name.to_owned()];
        call.extend(args.iter().map(|arg| arg.to_string_lossy().into_owned()));
        let index = state.calls.len();
        state.calls.push(call);
        if state
            .failure
            .as_ref()
            .is_some_and(|(fail_index, _)| *fail_index == index)
        {
            return Err(state.failure.take().expect("failure checked").1);
        }
        Ok(state.output.clone())
    }
}

pub(crate) struct RecordingSubscriber {
    logs: Arc<Mutex<Vec<String>>>,
}

impl RecordingSubscriber {
    pub(crate) fn new(logs: Arc<Mutex<Vec<String>>>) -> Self {
        Self { logs }
    }
}

struct FieldVisitor(String);

impl Visit for FieldVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }
}

impl Subscriber for RecordingSubscriber {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut visitor = FieldVisitor(format!("{}", event.metadata().level()));
        event.record(&mut visitor);
        self.logs.lock().expect("logs").push(visitor.0);
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}
