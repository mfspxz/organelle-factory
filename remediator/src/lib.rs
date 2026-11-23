//! Assembled factory-remediator library — factory units u1-u8 composed.
//!
//! Shape mirrors the factory assembly `lib.rs` (step5-route precedent):
//! one module per unit plus `build() -> organelle_core::Composed`.
//!
//! RESOLVED (2026-11-20T11:49Z, round 5): `u3` is the real factory
//! unit (8/8 tests, deepseek, 0 repairs) — the placeholder is gone.
//! See BLOCKED.md for the rounds 1–4 history.

pub mod u1;
pub mod u2;
pub mod u3;
pub mod u4;
pub mod u5;
pub mod u6;
pub mod u7;
pub mod u8;

/// Build the composed organelle: all units wired in goal order.
pub fn build() -> organelle_core::Composed {
    let mut composed = organelle_core::Composed::new("factory-remediator", organelle_core::Layer::Global);
    composed.add(Box::new(u1::JobState));
    composed.add(Box::new(u2::ReceiptReader));
    composed.add(Box::new(u3::ProcProbe));
    composed.add(Box::new(u4::OverlayProbe));
    composed.add(Box::new(u5::RepairPlan));
    composed.add(Box::new(u6::ReceiptSeal));
    composed.add(Box::new(u7::StateWriter));
    composed.add(Box::new(u8::Executor));
    composed
}
