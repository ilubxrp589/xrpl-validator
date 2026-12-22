#!/usr/bin/env python3
"""patch_tree.py <tree>: the signing-evidence harness, applied IDENTICALLY to a copy of each tree (faffe5e and
codec/halcyon-0.9) on the build machine, never committed.

Two input sources of `validation::sign_validation` are made settable, and nothing else in the engine changes:
  - the clock (`SystemTime::now()`, the validation's SigningTime): XRPL_EVIDENCE_NOW_UNIX, when set;
  - the per-process cookie (`process_cookie`, the validation's sfCookie): XRPL_EVIDENCE_COOKIE, when set.
Then one test module is appended to `peer/handshake.rs` (identical text for both trees; inside that module so it can
call the handshake's own header helpers), which writes every output to $EVIDENCE_OUT."""
import sys, os
tree = sys.argv[1]
here = os.path.dirname(os.path.abspath(__file__))
v = os.path.join(tree, "crates/xrpl-node/src/validation.rs")
s = open(v).read()
a = """    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();"""
b = """    let now_unix = std::env::var("XRPL_EVIDENCE_NOW_UNIX").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or_else(|| std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs());"""
assert s.count(a) == 1, "clock"
s = s.replace(a, b)
a = """fn process_cookie() -> u64 {
"""
b = """fn process_cookie() -> u64 {
    if let Some(c) = std::env::var("XRPL_EVIDENCE_COOKIE").ok().and_then(|v| v.parse::<u64>().ok()) {
        return c;
    }
"""
assert s.count(a) == 1, "cookie"
s = s.replace(a, b)
open(v, "w").write(s)
h = os.path.join(tree, "crates/xrpl-node/src/peer/handshake.rs")
s = open(h).read()
assert "mod zz_signing_evidence" not in s
s = s.rstrip("\n") + "\n\n" + open(os.path.join(here, "zz_signing_evidence.rs")).read()
open(h, "w").write(s)
print("patched", tree)
