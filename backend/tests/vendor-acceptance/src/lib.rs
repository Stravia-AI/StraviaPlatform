//! Wasm 合同测试的宿主适配器。每个操作独立包装场景，跨操作状态由用例显式共享。
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use stravia_runtime_contract::protocol::ir::AiStreamDelta;
use stravia_vendor_runtime::host::{
    HostFailure, HostHttpResponse, HostServices, HostStateCell, HostWebSocket, LogLevel,
    RuntimeEvent, StateError, StateScope,
};
use stravia_vendor_sdk::{
    ErrorKind,
    net::{self, ConnectRequest, Options, Request},
};

pub enum PrivateState<'a> {
    Stored(&'a Mutex<Option<Vec<u8>>>),
    Empty,
    ReadOnly(HostFailure),
    Forbidden,
}

/// 场景只处理同步准入及断言；网络等待仍由返回的响应或套接字负责。
pub trait Scenario: Send + Sync {
    const GENERATION: Option<u64> = None;
    const ALLOW_PLUGIN_SHAPES: bool = true;
    const WS_FAILURE: (ErrorKind, &'static str) = (ErrorKind::Trapped, "unexpected websocket");

    fn http_start(
        &self,
        request: Request,
        options: Options,
    ) -> Result<Arc<dyn HostHttpResponse>, HostFailure>;

    fn ws_connect(
        &self,
        _: ConnectRequest,
        _: Options,
    ) -> Result<Arc<dyn HostWebSocket>, HostFailure> {
        let (kind, message) = Self::WS_FAILURE;
        Err(HostFailure::new(kind, message))
    }

    fn private_state(&self) -> PrivateState<'_> {
        PrivateState::Forbidden
    }

    fn open_state(&self, _: StateScope, _: String) -> Result<Arc<dyn HostStateCell>, StateError> {
        Err(StateError::new(
            "unsupported",
            "state is unavailable in this context",
        ))
    }

    fn open_volatile_state(&self, _: String) -> Result<Arc<dyn HostStateCell>, StateError> {
        Err(StateError::new(
            "unsupported",
            "volatile state is unavailable in this context",
        ))
    }

    fn deltas(&self) -> Option<&Mutex<Vec<AiStreamDelta>>> {
        None
    }

    fn emit_event(&self, event: RuntimeEvent) -> Result<(), HostFailure> {
        if let (Some(deltas), RuntimeEvent::Delta(delta)) = (self.deltas(), event) {
            deltas.lock().push(delta);
        }
        Ok(())
    }

    fn log(&self, _: LogLevel, _: &str) {}
}

struct TestHost<S>(Arc<S>);

pub fn host<S: Scenario + 'static>(scenario: Arc<S>) -> Arc<dyn HostServices> {
    Arc::new(TestHost(scenario))
}

#[async_trait]
impl<S: Scenario> HostServices for TestHost<S> {
    fn http_start(
        &self,
        request: Request,
        options: Options,
    ) -> Result<Arc<dyn HostHttpResponse>, HostFailure> {
        self.0.http_start(request, options)
    }

    async fn ws_connect(
        &self,
        request: ConnectRequest,
        options: Options,
    ) -> Result<Arc<dyn HostWebSocket>, HostFailure> {
        self.0.ws_connect(request, options)
    }

    fn validate_net_option(&self, key: &str, value: &str) -> Result<(), net::OptionError> {
        net::validate_host_option(key, value)?;
        if !S::ALLOW_PLUGIN_SHAPES && key == net::keys::SHAPE && value != "default" {
            return Err(net::OptionError {
                key: key.into(),
                value: value.into(),
            });
        }
        Ok(())
    }

    async fn read_private_state(&self) -> Result<Option<Vec<u8>>, HostFailure> {
        match self.0.private_state() {
            PrivateState::Stored(slot) => Ok(slot.lock().clone()),
            PrivateState::Empty | PrivateState::ReadOnly(_) => Ok(None),
            PrivateState::Forbidden => Err(HostFailure::new(
                ErrorKind::Trapped,
                "unexpected state read",
            )),
        }
    }

    async fn write_private_state(&self, bytes: Vec<u8>) -> Result<(), HostFailure> {
        match self.0.private_state() {
            PrivateState::Stored(slot) => *slot.lock() = Some(bytes),
            PrivateState::Empty => (),
            PrivateState::ReadOnly(error) => return Err(error),
            PrivateState::Forbidden => {
                return Err(HostFailure::new(
                    ErrorKind::Trapped,
                    "unexpected state write",
                ));
            }
        }
        Ok(())
    }

    async fn open_state(
        &self,
        scope: StateScope,
        key: String,
    ) -> Result<Arc<dyn HostStateCell>, StateError> {
        self.0.open_state(scope, key)
    }

    async fn open_volatile_state(&self, key: String) -> Result<Arc<dyn HostStateCell>, StateError> {
        self.0.open_volatile_state(key)
    }

    async fn emit_event(&self, event: RuntimeEvent) -> Result<(), HostFailure> {
        self.0.emit_event(event)
    }

    fn log(&self, level: LogLevel, message: &str) {
        self.0.log(level, message);
    }

    fn generation_is_current(&self, generation: u64) -> bool {
        S::GENERATION.is_none_or(|current| generation == current)
    }
}
