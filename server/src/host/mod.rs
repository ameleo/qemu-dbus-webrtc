// SPDX-License-Identifier: MPL-2.0

//! The host itself: who may open its VMs, and its connection broker with the certificate the
//! host authenticates to it with. And what a session may exchange with its VM.

pub mod access;
pub mod attestation;
pub mod audit;
pub mod broker;
pub mod exchanges;
