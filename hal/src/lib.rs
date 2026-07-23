// Copyright 2025, The Android Open Source Project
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

//! Implementation of a HAL service for Weaver.
//!
//! This implementation relies on a `SerializedChannel` abstraction for a communication channel to
//! the trusted application (TA).  Incoming method invocations for the HAL service are converted
//! into corresponding request structures, which are then serialized (using CBOR) and sent down the
//! channel.  A serialized response is then read from the channel, which is deserialized into a
//! response structure.  The contents of this response structure are then used to populate the
//! return values of the HAL service method.

use android_hardware_weaver::aidl::android::hardware::weaver::{
    IWeaver::{BnWeaver, IWeaver, STATUS_FAILED},
    WeaverConfig::WeaverConfig,
    WeaverReadResponse::WeaverReadResponse,
    WeaverReadStatus::WeaverReadStatus,
};
use hal_hal::channel::{ChannelHalService, SerializedChannel};
use log::{error, info, warn};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use weaver_wire as wire;
use wire::{PerformOpReq, PerformOpResponse, PerformOpRsp, SlotKey, SlotValue};

/// Implementation of the `IWeaver` HAL service, communicating with a TA
/// in a secure environment via a communication channel.
pub struct WeaverService<T: SerializedChannel + 'static> {
    channel: Arc<Mutex<T>>,
    warm_up_unsupported: AtomicBool,
}

impl<T: SerializedChannel + 'static> WeaverService<T> {
    /// Construct a new instance that uses the provided channel.
    pub fn new(channel: Arc<Mutex<T>>) -> Self {
        Self { channel, warm_up_unsupported: AtomicBool::new(false) }
    }
    /// Create a new instance wrapped in a proxy object.
    pub fn new_as_binder(channel: Arc<Mutex<T>>) -> binder::Strong<dyn IWeaver> {
        BnWeaver::new_binder(Self::new(channel), binder::BinderFeatures::default())
    }
}

impl<T: SerializedChannel> ChannelHalService<T> for WeaverService<T> {
    fn channel(&self) -> MutexGuard<'_, T> {
        self.channel.lock().unwrap()
    }
}

impl<T: SerializedChannel + Send> binder::Interface for WeaverService<T> {}

/// Implement the `IWeaver` interface by translating incoming method invocations into request
/// messages, which are passed to the TA.  The corresponding response from the TA is then parsed and
/// the return values extracted.
impl<T: SerializedChannel> IWeaver for WeaverService<T> {
    fn getConfig(&self) -> binder::Result<WeaverConfig> {
        const OP: &str = "get_config";
        let req = PerformOpReq::GetConfig(wire::GetConfigRequest {});
        match self.execute_req(req)? {
            PerformOpResponse::Ok(PerformOpRsp::GetConfig(rsp)) => Ok(WeaverConfig {
                slots: rsp.num_slots,
                keySize: rsp.key_size,
                valueSize: rsp.value_size,
            }),
            PerformOpResponse::Err => Err(status_failed_binder_status(OP)),
            _ => Err(exception_binder_status(OP, binder::ExceptionCode::ILLEGAL_STATE)),
        }
    }

    fn read(&self, slot_id: i32, key: &[u8]) -> binder::Result<WeaverReadResponse> {
        const OP: &str = "read";
        let req = PerformOpReq::Read(wire::ReadRequest { slot_id, key: SlotKey(key.to_vec()) });
        match self.execute_req(req)? {
            PerformOpResponse::Ok(PerformOpRsp::Read(rsp)) => Ok(WeaverReadResponse {
                status: WeaverReadStatus::OK,
                timeout: 0,
                value: rsp.value.0.clone(),
            }),
            PerformOpResponse::Ok(_) => {
                Err(exception_binder_status(OP, binder::ExceptionCode::ILLEGAL_STATE))
            }
            PerformOpResponse::Throttle(timeout) => {
                info!("{OP} failed: retry-in-{timeout}-ms");
                Ok(WeaverReadResponse {
                    status: WeaverReadStatus::THROTTLE,
                    timeout,
                    value: Vec::new(),
                })
            }
            PerformOpResponse::IncorrectKey(timeout) => {
                info!("{OP} failed: incorrect key, retry-in-{timeout} ms");
                Ok(WeaverReadResponse {
                    status: WeaverReadStatus::INCORRECT_KEY,
                    timeout,
                    value: Vec::new(),
                })
            }
            PerformOpResponse::Err | PerformOpResponse::IllegalArgument => {
                error!("{OP} failed");
                Ok(WeaverReadResponse {
                    status: WeaverReadStatus::FAILED,
                    timeout: 0,
                    value: Vec::new(),
                })
            }
            _ => Err(exception_binder_status(OP, binder::ExceptionCode::ILLEGAL_STATE)),
        }
    }

    fn write(&self, slot_id: i32, key: &[u8], value: &[u8]) -> binder::Result<()> {
        const OP: &str = "write";
        let req = PerformOpReq::Write(wire::WriteRequest {
            slot_id,
            key: SlotKey(key.to_vec()),
            value: SlotValue(value.to_vec()),
        });
        match self.execute_req(req)? {
            PerformOpResponse::Ok(PerformOpRsp::Write(_rsp)) => Ok(()),
            PerformOpResponse::Err | PerformOpResponse::IllegalArgument => {
                Err(status_failed_binder_status(OP))
            }
            _ => Err(exception_binder_status(OP, binder::ExceptionCode::ILLEGAL_STATE)),
        }
    }

    fn warmUp(&self) -> binder::Result<()> {
        const OP: &str = "warmUp";
        if self.warm_up_unsupported.load(Ordering::Relaxed) {
            return Ok(());
        }
        let req = PerformOpReq::WarmUp(wire::WarmUpRequest {});
        match self.execute_req(req)? {
            PerformOpResponse::Ok(PerformOpRsp::WarmUp(_rsp)) => Ok(()),
            PerformOpResponse::UnsupportedOperation => {
                info!("{OP}: unsupported on TA");
                // Since the TA does not support warmUp, save this information in
                // `warm_up_unsupported` by setting it to true. Future calls to warmUp then will
                // return from the HAL without needing to make a round-trip to the TA.
                self.warm_up_unsupported.store(true, Ordering::Relaxed);
                Ok(())
            }
            PerformOpResponse::Err => Err(status_failed_binder_status(OP)),
            _ => Err(exception_binder_status(OP, binder::ExceptionCode::ILLEGAL_STATE)),
        }
    }

    fn getTimeout(&self, slot_id: i32) -> binder::Result<i64> {
        const OP: &str = "getTimeout";
        let req = PerformOpReq::GetTimeout(wire::GetTimeoutRequest { slot_id });
        match self.execute_req(req)? {
            PerformOpResponse::Ok(PerformOpRsp::GetTimeout(rsp)) => Ok(rsp.timeout),
            PerformOpResponse::IllegalArgument => {
                Err(exception_binder_status(OP, binder::ExceptionCode::ILLEGAL_ARGUMENT))
            }
            PerformOpResponse::UnsupportedOperation => {
                Err(exception_binder_status(OP, binder::ExceptionCode::UNSUPPORTED_OPERATION))
            }
            PerformOpResponse::Err => Err(status_failed_binder_status(OP)),
            _ => Err(exception_binder_status(OP, binder::ExceptionCode::ILLEGAL_STATE)),
        }
    }
}

fn exception_binder_status(op: &str, ec: binder::ExceptionCode) -> binder::Status {
    error!("{op} failed: {ec:?}");
    binder::Status::new_exception(ec, None)
}

fn status_failed_binder_status(op: &str) -> binder::Status {
    warn!("{op} failed: status failed");
    binder::Status::new_service_specific_error(STATUS_FAILED, None)
}
