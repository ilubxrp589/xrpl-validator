//! Catch-up 3 drill: a validation that reaches the engine before its validator's manifest is counted from a later copy
//! (`xrplf/quantum` @ab285170bf, a5c67f8), and the untrusted manifest tiers of rippled 3.5.0 run on live gossip.
//!
//! Two listen-only connections to a local network, both through the engine's own handshake:
//! - `--now ADDR`: every frame handled as it arrives, except its `TMManifests`, which are held back
//!   (`--withhold-manifests now`, the default). This path brings each validation before any manifest.
//! - `--late ADDR`: every frame handled `--delay` seconds after it arrived (pings answered at once). Its `TMManifests`
//!   (the node's whole cache, sent at connection) and then its copies of the same validations arrive late, in order.
//!
//! Both paths feed one handler, in the order the frames are due, that makes exactly `live_viewer`'s calls: the duplicate
//! filter (`SeenMessages::first_copy`, cleared every `--clear-every` seconds as `live_viewer` clears it), the checks that
//! hand back what xrpld would parse again (`check_validation`, `after_proposal`), the manifest cache (`on_gossip`), the
//! untrusted tiers (`on_valid_validation`), and the engine's tally of the masters in `--trusted`. Beside it a shadow
//! filter applies the rule until 2026-12-09 (nothing handed back) to the same frames at the same moments, with its own
//! tally: what the engine would have counted before this change.
//!
//!   pq_unresolved_listen --now 127.0.0.1:15911 --late 127.0.0.1:15912 --delay 12 --network-id 24199 --algo uov \
//!     --trusted trusted.hex --rules tiers --secs 90 --out capture.json [--stop-file F]
//!
//! Local networks only (127.0.0.1). Sends nothing but pongs. Exit 0 when every check passes.

use std::collections::BTreeMap;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::codec::Framed;
use xrpl_node::consensus::sig_verify::{signing_key_of, split_validation_blob, verify_proposal, SigOutcome};
use xrpl_node::consensus_record::parse_validation;
use xrpl_node::manifests::{self, UntrustedRules};
use xrpl_node::own_validated::Tally;
use xrpl_node::peer::seen::SeenMessages;
use xrpl_node::peer::{codec::MessageCodec, handshake::outbound_handshake, identity::NodeIdentity, message::PeerMessage, protocol};
use xrpl_node::pq;

fn is_local(peer: &str) -> bool {
    let host = peer.rsplit_once(':').map_or(peer, |(h, _)| h).trim_matches(|c| c == '[' || c == ']');
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

fn outcome(o: SigOutcome) -> &'static str {
    match o {
        SigOutcome::Valid => "Valid",
        SigOutcome::Invalid => "Invalid",
        SigOutcome::Unsupported => "Unsupported",
    }
}

fn short(b: &[u8]) -> String {
    format!("{}…", hex::encode_upper(&b[..b.len().min(6)]))
}

/// A frame, due to the handler: which path, when it reached the listener, and the message.
struct Frame {
    path: &'static str,
    arrived_ms: u64,
    msg: PeerMessage,
}

/// One connection: answers pings at once, holds every other frame back `delay` and hands it on.
async fn connect(
    path: &'static str,
    peer: String,
    network_id: u32,
    delay: Duration,
    started: Instant,
    tx: mpsc::UnboundedSender<Frame>,
) -> Result<Vec<u8>, String> {
    let identity = NodeIdentity::generate().map_err(|e| format!("identity: {e}"))?;
    let hs = outbound_handshake(&peer, &identity, network_id).await.map_err(|e| format!("{path} ({peer}): {e}"))?;
    let peer_key = hs.peer_public_key.clone();
    let mut framed = Framed::new(hs.stream, MessageCodec);
    framed.read_buffer_mut().extend_from_slice(&hs.remaining_bytes);
    // The delay line: frames leave in arrival order, each `delay` after it arrived.
    let (dtx, mut drx) = mpsc::unbounded_channel::<(Instant, Frame)>();
    tokio::spawn(async move {
        while let Some((due, f)) = drx.recv().await {
            tokio::time::sleep_until(due).await;
            if tx.send(f).is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        while let Some(Ok(msg)) = framed.next().await {
            if let PeerMessage::Ping(p) = &msg {
                if p.r#type == protocol::tm_ping::PingType::PtPing as i32 {
                    let pong = protocol::TmPing { r#type: protocol::tm_ping::PingType::PtPong as i32, seq: p.seq, ping_time: p.ping_time, net_time: None };
                    if framed.send(PeerMessage::Ping(pong)).await.is_err() {
                        break;
                    }
                }
                continue;
            }
            let now = Instant::now();
            let f = Frame { path, arrived_ms: now.duration_since(started).as_millis() as u64, msg };
            if dtx.send((now + delay, f)).is_err() {
                break;
            }
        }
    });
    Ok(peer_key)
}

/// What became of one distinct validation (or proposal), copy by copy.
#[derive(Default)]
struct Seen {
    kind: &'static str,
    who: String,
    ledger_seq: u32,
    ledger_hash: Option<[u8; 32]>,
    /// (path, due ms, what the handler did: "skipped", or the outcome with "unresolved"/"handed back").
    copies: Vec<(String, u64, String)>,
    /// The first check found the reference unresolved.
    first_unresolved: bool,
    /// Valid and counted by the handler (new rule), at this ms.
    counted_new: Option<u64>,
    /// What the filter until 2026-12-09 would have done: counted at this ms.
    counted_old: Option<u64>,
    valid_checks: u32,
    /// The filters' clear count at each `Valid` check: a copy checked again after a clear (as `live_viewer` forgets
    /// everything every 30 s) is expected; two `Valid` checks between the same two clears would be a filter fault.
    valid_epochs: Vec<u32>,
    data: Option<String>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let arg = |k: &str, d: &str| -> String {
        args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned().unwrap_or_else(|| d.to_string())
    };
    let now_peer = arg("--now", "127.0.0.1:15911");
    let late_peer = arg("--late", "127.0.0.1:15912");
    let delay = Duration::from_secs(arg("--delay", "12").parse()?);
    let network_id: u32 = arg("--network-id", "24199").parse()?;
    let secs: u64 = arg("--secs", "90").parse()?;
    let out = arg("--out", "pq-unresolved-capture.json");
    let stop_file = arg("--stop-file", "");
    let clear_every = Duration::from_secs(arg("--clear-every", "30").parse()?);
    let withhold = arg("--withhold-manifests", "now");
    let algo = arg("--algo", "uov");
    for p in [&now_peer, &late_peer] {
        if !is_local(p) {
            return Err(format!("{p} is not on this machine: this drill listens to a local network only").into());
        }
    }
    // The post-quantum profile: AlphaNet's for UOV (the only branch that has it), with QuantumUOV and OnChainManifests
    // on as the network has them in genesis; the quantum profile for ML-DSA-44.
    let profile = if algo == "uov" { pq::Profile::AlphaNet } else { pq::Profile::Quantum };
    pq::force_profile(Some(profile));
    pq::force_quantum(Some(true));
    pq::force_quantum_uov(Some(algo == "uov"));
    pq::force_on_chain_manifests(Some(true));
    pq::set_network_id(network_id);
    // The untrusted rules: the profile's (AUF has no tiers), or `--rules tiers` (Q5, rippled 3.5.0) / `--rules cap`.
    let rules = match arg("--rules", "profile").as_str() {
        "tiers" => Some(UntrustedRules::Tiers),
        "cap" => Some(UntrustedRules::Cap),
        "profile" => None,
        other => return Err(format!("--rules is tiers, cap or profile, not {other}").into()),
    };
    manifests::update(|c| c.set_rules(rules));
    let rules_in_force = manifests::with(|c| c.rules());

    // The trusted masters (hex names, one a line, as xrpld's [validators]): the tally's, and Uncapped in the cache.
    let mut trusted: Vec<Vec<u8>> = Vec::new();
    let trusted_path = arg("--trusted", "");
    if !trusted_path.is_empty() {
        for line in std::fs::read_to_string(&trusted_path)?.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            trusted.push(hex::decode(line)?);
        }
    }
    manifests::set_trusted(trusted.clone());
    let mut tally_new = Tally::default();
    let mut tally_old = Tally::default();
    let unl: Vec<(String, Option<String>)> = trusted.iter().map(|m| (hex::encode_upper(m), None)).collect();
    tally_new.set_unl(&unl);
    tally_old.set_unl(&unl);
    let label_of = |master: &[u8]| -> String {
        let i = trusted.iter().position(|t| t == master);
        format!("{}{}", i.map_or("untrusted ".to_string(), |i| format!("trusted #{} ", i + 1)), short(master))
    };
    println!(
        "rules: {rules_in_force:?}; {} trusted masters, quorum {}; --now {now_peer} (its TMManifests {}), --late {late_peer} (+{} s)",
        trusted.len(),
        tally_new.quorum(),
        if withhold == "now" { "held back" } else { "handled" },
        delay.as_secs()
    );

    let _ = rustls::crypto::ring::default_provider().install_default();
    let started = Instant::now();
    let (tx, mut rx) = mpsc::unbounded_channel::<Frame>();
    let now_key = connect("now", now_peer.clone(), network_id, Duration::ZERO, started, tx.clone()).await?;
    let late_key = connect("late", late_peer.clone(), network_id, delay, started, tx.clone()).await?;
    drop(tx);
    println!("connected: now {} ({} bytes identity), late {} ({} bytes)", short(&now_key), now_key.len(), short(&late_key), late_key.len());

    let seen_new = SeenMessages::new();
    let seen_old = SeenMessages::new();
    let mut last_clear = Duration::ZERO;
    let mut clears = 0u32;
    let mut items: BTreeMap<u64, Seen> = BTreeMap::new();
    let mut order: Vec<u64> = Vec::new();
    let mut gossip: Vec<Value> = Vec::new();
    let mut withheld = 0usize;
    let mut tier_events: Vec<Value> = Vec::new();
    let mut other: BTreeMap<String, u64> = BTreeMap::new();
    let mut manifest_at: Option<u64> = None;
    let deadline = started + Duration::from_secs(secs);
    let mut stopped = "the run's time was up";

    loop {
        let f = match tokio::time::timeout_at(deadline.min(Instant::now() + Duration::from_secs(1)), rx.recv()).await {
            Ok(Some(f)) => f,
            Ok(None) => {
                stopped = "both connections closed";
                break;
            }
            Err(_) => {
                if Instant::now() >= deadline {
                    break;
                }
                if !stop_file.is_empty() && std::path::Path::new(&stop_file).exists() {
                    stopped = "the stop file";
                    break;
                }
                continue;
            }
        };
        let due = started.elapsed();
        let due_ms = due.as_millis() as u64;
        // live_viewer forgets every message every 30 s; both filters here alike.
        if due.saturating_sub(last_clear) >= clear_every {
            seen_new.clear();
            seen_old.clear();
            last_clear = due;
            clears += 1;
        }
        let key = SeenMessages::key(&f.msg);
        let copy = format!("{} (arrived {} ms)", f.path, f.arrived_ms);
        match &f.msg {
            PeerMessage::Manifests(m) => {
                if f.path == "now" && withhold == "now" {
                    withheld += m.list.len();
                    continue;
                }
                let list: Vec<Vec<u8>> = m.list.iter().map(|x| x.stobject.clone()).collect();
                let r = manifests::on_gossip(&list);
                if r.accepted > 0 && manifest_at.is_none() {
                    manifest_at = Some(due_ms);
                }
                println!("[{:>6} ms] manifests from {}: {} of {} stored {:?}", due_ms, f.path, r.accepted, r.received, r.results);
                gossip.push(json!({"due_ms": due_ms, "path": f.path, "received": r.received, "stored": r.accepted, "relayed": r.relayed,
                    "probation": r.probation, "throttled": r.throttled, "results": r.results}));
            }
            PeerMessage::Validation(v) => {
                let blob = &v.validation;
                let key_field = split_validation_blob(blob).map(|s| s.signing_pub_key).unwrap_or_default();
                let seq = ledger_seq_of(blob);
                let it = items.entry(key).or_insert_with(|| {
                    order.push(key);
                    Seen { kind: "validation", ledger_seq: seq, ledger_hash: ledger_hash_of(blob), data: Some(hex::encode_upper(blob)), ..Default::default() }
                });
                let old_first = seen_old.first_copy(key);
                if !seen_new.first_copy(key) {
                    it.copies.push((copy, due_ms, "skipped (a copy)".into()));
                    continue;
                }
                // Exactly live_viewer's call: checked, and handed back when xrpld would parse a copy again.
                let check = seen_new.check_validation(key, blob);
                let resolved = signing_key_of(&key_field).map(|k| k.into_owned());
                let master = resolved.as_ref().and_then(|k| manifests::master_of(k));
                it.who = master.as_deref().map(label_of).unwrap_or_else(|| format!("unresolved {}", short(&key_field)));
                let mut what = outcome(check.outcome).to_string();
                if check.unresolved_reference {
                    what += ", reference unresolved";
                }
                if check.copy_parsed_again() {
                    what += ", handed back";
                }
                if it.copies.is_empty() {
                    it.first_unresolved = check.unresolved_reference;
                }
                it.copies.push((copy, due_ms, what));
                if check.outcome == SigOutcome::Valid {
                    it.valid_checks += 1;
                    it.valid_epochs.push(clears);
                    if let Some(p) = parse_validation(blob, due_ms) {
                        tally_new.vote(&p.signing_key, p.ledger_seq, p.ledger_hash, p.full, due_ms);
                        // The tiers: a valid validation of a validator no list names (live_viewer's call).
                        if let Some(m) = manifests::on_valid_validation(&p.signing_key) {
                            let master = manifests::master_of(&p.signing_key).unwrap_or_default();
                            let tier = manifests::with(|c| c.tier_of(&master));
                            println!("[{:>6} ms] {}: its manifest made live by this validation (xrpld would relay its {} bytes); tier now {:?}", due_ms, label_of(master.as_slice()), m.len(), tier);
                            tier_events.push(json!({"due_ms": due_ms, "master": short(&master), "relay_bytes": m.len(), "tier_after": format!("{tier:?}")}));
                        }
                    }
                    it.counted_new.get_or_insert(due_ms);
                }
                // The filter until 2026-12-09: it checks only a first copy of its own, which happens only when this
                // one is also a first copy (it never forgets more than the new filter), so the check above is its check.
                if old_first && check.outcome == SigOutcome::Valid {
                    if let Some(p) = parse_validation(blob, due_ms) {
                        tally_old.vote(&p.signing_key, p.ledger_seq, p.ledger_hash, p.full, due_ms);
                    }
                    it.counted_old.get_or_insert(due_ms);
                }
            }
            PeerMessage::ProposeSet(p) => {
                let it = items.entry(key).or_insert_with(|| {
                    order.push(key);
                    Seen { kind: "proposal", ..Default::default() }
                });
                let old_first = seen_old.first_copy(key);
                if !seen_new.first_copy(key) {
                    it.copies.push((copy, due_ms, "skipped (a copy)".into()));
                    continue;
                }
                let o = verify_proposal(&p.node_pub_key, &p.signature, p.propose_seq, p.close_time, &p.previousledger, &p.current_tx_hash);
                seen_new.after_proposal(key, o);
                let resolved = signing_key_of(&p.node_pub_key).map(|k| k.into_owned());
                let master = resolved.as_ref().and_then(|k| manifests::master_of(k));
                it.who = master.as_deref().map(label_of).unwrap_or_else(|| format!("unresolved {}", short(&p.node_pub_key)));
                if it.copies.is_empty() {
                    it.first_unresolved = o == SigOutcome::Unsupported && pq::is_validator_reference(&p.node_pub_key) && resolved.is_none();
                }
                it.copies.push((copy, due_ms, outcome(o).to_string()));
                if o == SigOutcome::Valid {
                    it.valid_checks += 1;
                    it.counted_new.get_or_insert(due_ms);
                    if old_first {
                        it.counted_old.get_or_insert(due_ms);
                    }
                }
            }
            m => *other.entry(format!("{} from {}", m.name(), f.path)).or_default() += 1,
        }
    }

    // ---- the record and the checks ---------------------------------------------------------------------------------
    let manifest_at = manifest_at.unwrap_or(u64::MAX);
    let mut checks: Vec<(bool, String)> = Vec::new();
    let vals: Vec<&Seen> = order.iter().map(|k| &items[k]).filter(|s| s.kind == "validation").collect();
    let props: Vec<&Seen> = order.iter().map(|k| &items[k]).filter(|s| s.kind == "proposal").collect();
    let early = |v: &&&Seen| v.first_unresolved;
    let early_vals: Vec<&&Seen> = vals.iter().filter(early).collect();
    let recovered = early_vals.iter().filter(|s| s.counted_new.is_some()).count();
    let with_later_copy = early_vals.iter().filter(|s| later_copy(s, manifest_at)).count();
    let lost_old = early_vals.iter().filter(|s| s.counted_new.is_some() && s.counted_old.is_none()).count();
    let early_props: Vec<&&Seen> = props.iter().filter(early).collect();
    let props_recovered = early_props.iter().filter(|s| s.counted_new.is_some()).count();
    let invalid = vals.iter().chain(props.iter()).filter(|s| s.copies.iter().any(|(_, _, w)| w.starts_with("Invalid"))).count();
    // A copy checked again after one of the 30 s clears is what live_viewer does too; within one interval it would be
    // the filter failing.
    let after_clear = vals.iter().filter(|s| s.valid_checks > 1).count();
    let twice = vals.iter().filter(|s| (1..s.valid_epochs.len()).any(|i| s.valid_epochs[..i].contains(&s.valid_epochs[i]))).count();

    checks.push((manifest_at != u64::MAX, format!("the manifests arrived by gossip on the late path ({} ms); {} manifests from the now path held back", if manifest_at == u64::MAX { 0 } else { manifest_at }, withheld)));
    checks.push((!early_vals.is_empty(), format!("{} validations arrived before their manifest: Unsupported, their reference unresolved, handed back", early_vals.len())));
    checks.push((with_later_copy > 0 && recovered == with_later_copy, format!("each of the {with_later_copy} whose copy came after the manifest was parsed again and counted ({recovered} counted)")));
    checks.push((twice == 0, format!("no validation checked Valid twice between two clears of the filter ({twice}; {after_clear} checked again after a 30 s clear, as live_viewer does)")));
    checks.push((invalid == 0, format!("no message Invalid ({invalid})")));
    checks.push((early_props.is_empty() || props_recovered > 0, format!("{} proposals arrived before their manifest; {props_recovered} checked again from a later copy, Valid", early_props.len())));
    // The old filter's loss: shown, not required (a 30 s clear between two copies hides it by chance).
    println!("the filter until 2026-12-09 would have counted {} of those {}: {lost_old} lost", recovered - lost_old, recovered);

    // Ledgers: the most trusted validations counted for each (ledger, hash), new rule and old.
    let quorum = tally_new.quorum();
    let mut ledgers: BTreeMap<(u32, [u8; 32]), ()> = BTreeMap::new();
    for v in &vals {
        if let Some(h) = v.ledger_hash {
            ledgers.insert((v.ledger_seq, h), ());
        }
    }
    let ledger_rows: Vec<Value> = ledgers
        .keys()
        .map(|(s, h)| {
            let (n, o) = (tally_new.count(*s, h), tally_old.count(*s, h));
            json!({"ledger_index": s, "ledger_hash": hex::encode_upper(h), "trusted_new": n, "trusted_old": o, "quorum": quorum,
                   "validated_new": n >= quorum && quorum > 0, "validated_old": o >= quorum && quorum > 0})
        })
        .collect();
    let v_new = ledger_rows.iter().filter(|r| r["validated_new"] == true).count();
    let v_old = ledger_rows.iter().filter(|r| r["validated_old"] == true).count();
    let old_not_new = ledger_rows.iter().filter(|r| r["validated_old"] == true && r["validated_new"] != true).count();
    let over = ledger_rows.iter().filter(|r| r["trusted_new"].as_u64().unwrap_or(0) as usize > trusted.len()).count();
    checks.push((over == 0, format!("no ledger counted more trusted validators than there are ({over})")));
    checks.push((v_new > 0 && old_not_new == 0 && v_new >= v_old, format!("the tally: {v_new} ledgers at quorum ({quorum}) with the new filter, {v_old} with the old; none the old reached and the new did not")));

    // The tiers (when an untrusted validator is heard): its manifest stored in probation, made live by a validation.
    let (live, probation) = manifests::with(|c| c.tier_counts());
    let totals = manifests::with(|c| c.totals());
    let untrusted_held: Vec<Value> = manifests::with(|c| {
        c.masters()
            .filter(|(m, _)| !trusted.contains(m))
            .map(|(m, h)| json!({"master": short(m), "sequence": h.sequence, "source": h.source.name(), "tier": format!("{:?}", c.tier_of(m))}))
            .collect()
    });
    if rules_in_force == UntrustedRules::Tiers && !untrusted_held.is_empty() {
        let probation_first = gossip.iter().any(|g| g["probation"].as_u64().unwrap_or(0) > 0);
        checks.push((probation_first && totals.promoted as usize >= untrusted_held.len() && live >= untrusted_held.len(),
            format!("tiers: {} untrusted manifest(s) stored AcceptedProbation, {} promoted to live by a valid validation; live {live}, probation {probation}", untrusted_held.len(), totals.promoted)));
    }
    let failed = checks.iter().filter(|(ok, _)| !ok).count();
    for (ok, what) in &checks {
        println!("  {} {what}", if *ok { "ok  " } else { "FAIL" });
    }

    let row = |s: &Seen| {
        json!({"kind": s.kind, "who": s.who, "ledger_seq": s.ledger_seq, "ledger_hash": s.ledger_hash.map(hex::encode_upper),
               "first_unresolved": s.first_unresolved, "counted_new_ms": s.counted_new, "counted_old_ms": s.counted_old,
               "copies": s.copies.iter().map(|(p, at, w)| json!({"copy": p, "due_ms": at, "handled": w})).collect::<Vec<_>>(),
               "data": if s.first_unresolved { s.data.clone() } else { None }})
    };
    let record = json!({
        "what": "catch-up 3 drill: validations before their manifest, counted from a later copy; the untrusted tiers on live gossip",
        "now": now_peer, "late": late_peer, "delay_secs": delay.as_secs(), "network_id": network_id, "algo": algo,
        "profile": format!("{profile:?}"), "rules": format!("{rules_in_force:?}"), "withhold_manifests": withhold,
        "trusted": trusted.iter().map(|m| hex::encode_upper(m)).collect::<Vec<_>>(), "quorum": quorum,
        "secs": secs, "ended": stopped, "clears": clears, "clear_every_secs": clear_every.as_secs(),
        "manifests_first_stored_ms": (manifest_at != u64::MAX).then_some(manifest_at), "manifests_withheld": withheld,
        "gossip": gossip, "tier_events": tier_events,
        "tiers_at_end": {"live": live, "probation": probation, "promoted": totals.promoted, "demoted": totals.demoted,
                         "probation_evicted": totals.probation_evicted, "throttled": totals.throttled, "untrusted_held": untrusted_held},
        "summary": {"validations": vals.len(), "proposals": props.len(), "early_validations": early_vals.len(),
                    "early_with_later_copy": with_later_copy, "recovered": recovered, "lost_with_old_filter": lost_old,
                    "early_proposals": early_props.len(), "proposals_recovered": props_recovered,
                    "checked_again_after_a_clear": after_clear,
                    "ledgers_at_quorum_new": v_new, "ledgers_at_quorum_old": v_old},
        "ledgers": ledger_rows,
        "validations": vals.iter().map(|s| row(*s)).collect::<Vec<_>>(),
        "proposals": props.iter().filter(|s| s.first_unresolved).map(|s| row(*s)).collect::<Vec<_>>(),
        "other_messages": other,
        "checks": checks.iter().map(|(ok, w)| json!({"ok": ok, "what": w})).collect::<Vec<_>>(),
        "failed_checks": failed,
    });
    std::fs::write(&out, serde_json::to_string_pretty(&record)?)?;
    println!("{}: {} checks, {failed} failed → {out}", if failed == 0 { "PASS" } else { "FAIL" }, checks.len());
    std::process::exit(i32::from(failed > 0));
}

/// Whether a copy after the first was handled once the manifests were stored.
fn later_copy(s: &Seen, manifest_at: u64) -> bool {
    s.copies.iter().skip(1).any(|(_, at, _)| *at >= manifest_at)
}

/// A validation's ledger sequence, when its first two fields are `sfFlags` and `sfLedgerSequence` (as xrpld writes them).
fn ledger_seq_of(blob: &[u8]) -> u32 {
    let u32_at = |at: usize| blob.get(at..at + 4).and_then(|b| <[u8; 4]>::try_from(b).ok()).map(u32::from_be_bytes);
    match (blob.first(), blob.get(5), u32_at(6)) {
        (Some(0x22), Some(0x26), Some(seq)) => seq,
        _ => 0,
    }
}

/// A validation's `LedgerHash`, read without checking anything (the engine's own field reader).
fn ledger_hash_of(blob: &[u8]) -> Option<[u8; 32]> {
    // parse_validation needs the signer resolved; the hash does not.
    let mut i = 0;
    while i < blob.len() {
        let b0 = blob[i];
        let (t, f, h) = match (b0 >> 4, b0 & 0x0F) {
            (0, 0) => (*blob.get(i + 1)?, *blob.get(i + 2)?, 3),
            (0, f) => (*blob.get(i + 1)?, f, 2),
            (t, 0) => (t, *blob.get(i + 1)?, 2),
            (t, f) => (t, f, 1),
        };
        let at = i + h;
        let (len, pfx) = match t {
            1 => (2, 0),
            2 => (4, 0),
            3 => (8, 0),
            4 => (16, 0),
            5 => (32, 0),
            16 => (1, 0),
            17 => (20, 0),
            7 | 8 | 19 => {
                let b = *blob.get(at)? as usize;
                if b <= 192 {
                    (b, 1)
                } else if b <= 240 {
                    (193 + (b - 193) * 256 + *blob.get(at + 1)? as usize, 2)
                } else {
                    (12_481 + (b - 241) * 65_536 + *blob.get(at + 1)? as usize * 256 + *blob.get(at + 2)? as usize, 3)
                }
            }
            _ => return None,
        };
        if (t, f) == (5, 1) {
            return blob.get(at + pfx..at + pfx + 32).and_then(|s| <[u8; 32]>::try_from(s).ok());
        }
        i = at + pfx + len;
    }
    None
}
