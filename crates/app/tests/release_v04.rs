// The v0.4 release tests are included at the crate root so their harness names
// are exactly `t066_live_crash_recovery_and_conflicts`,
// `t066_live_encoding_roundtrip` and `t066_live_split_readonly_and_watchers`
// (no module prefix).
include!("../../../tests/releases/v04/mod.rs");
