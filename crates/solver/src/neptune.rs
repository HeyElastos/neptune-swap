//! A party's own Neptune wallet: its `neptune-provider`, driven over stdin and
//! stdout exactly as the elastOS Runtime drives it (one JSON request line in,
//! one reply line out). Each party has its own data folder and so its own seed.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

pub struct Provider {
    pub binary: PathBuf,
    pub data: PathBuf,
    /// For example `neptune-regtest`.
    pub network: String,
    /// The provider's startup config (`NEPTUNE_PROVIDER_CONFIG`).
    pub config: String,
}

/// How long one provider call may take: above the slowest proof (a lock, a claim, a refund)
/// on this machine, and well below the claim margin (`SOLVER_PROVIDER_CALL_SECS`, default 600).
fn call_limit() -> std::time::Duration {
    let secs = std::env::var("SOLVER_PROVIDER_CALL_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(600);
    std::time::Duration::from_secs(secs)
}

/// The largest provider reply read (a whole journal, a restore's findings).
const MAX_REPLY_BYTES: u64 = 64 << 20;

impl Provider {
    /// `op` with `body`'s fields, on this party's network. Returns `data`.
    pub fn call(&self, op: &str, mut body: Value) -> Result<Value> {
        body["op"] = json!(op);
        body["network"] = json!(self.network);
        let mut child = Command::new(&self.binary)
            .env("NEPTUNE_PROVIDER_CONFIG", &self.config)
            .env("NEPTUNE_PROVIDER_DATA", &self.data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("starting {}", self.binary.display()))?;
        child.stdin.take().context("stdin")?.write_all(format!("{body}\n").as_bytes())?;
        // The reply is read while the call runs: a reply larger than the pipe holds would
        // otherwise keep the provider from ever exiting.
        let stdout = child.stdout.take().context("stdout")?;
        let reader = std::thread::spawn(move || {
            let mut out = Vec::new();
            std::io::Read::read_to_end(&mut std::io::Read::take(stdout, MAX_REPLY_BYTES), &mut out).map(|_| out)
        });
        // A call that does not return in time is ended, so one slow node never stops the
        // other deals (their claims may be due); the pass tries it again later.
        let deadline = std::time::Instant::now() + call_limit();
        while child.try_wait()?.is_none() {
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                bail!("{op}: no answer within {} s; trying again on a later pass", call_limit().as_secs());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let out = reader.join().map_err(|_| anyhow::anyhow!("{op}: the reply reader stopped"))??;
        let line = String::from_utf8(out)?;
        let reply: Value = serde_json::from_str(line.lines().next().context("no reply")?)?;
        if reply["status"] != "ok" {
            bail!("{op}: {}", reply["message"].as_str().unwrap_or("failed"));
        }
        Ok(reply.get("data").cloned().unwrap_or(Value::Null))
    }

    /// Syncs until the wallet is at the node's tip, for as long as each call
    /// moves it on; five calls in a row without progress end it.
    pub fn sync(&self) -> Result<()> {
        let (mut last, mut stalled) = (None, 0);
        loop {
            let step = self.call("wallet_sync", json!({}))?;
            if step["done"] == true {
                return Ok(());
            }
            let height = step["synced_height"].as_u64();
            stalled = if height > last { 0 } else { stalled + 1 };
            last = height.max(last);
            if stalled >= 5 {
                bail!("the wallet does not catch up with its node");
            }
        }
    }

    /// Total balance in NPT, as the provider prints it.
    pub fn balance(&self) -> Result<String> {
        self.sync()?;
        Ok(self.call("wallet_balance", json!({}))?["balance"]["total"].as_str().unwrap_or("0").to_string())
    }

    /// The node's height, as its status says (no wallet sync).
    pub fn node_height(&self) -> Result<u64> {
        self.call("status", json!({}))?["height"].as_u64().context("no node height")
    }

    pub fn tip(&self) -> Result<u64> {
        self.sync()?;
        self.call("wallet_status", json!({}))?["synced_height"].as_u64().context("no synced height")
    }
}

/// NPT smallest units (nau, 4·10^30 per NPT) as the provider's decimal text.
pub fn npt_text(units: u128) -> String {
    use light_core::neptune_consensus::type_scripts::native_currency_amount::NativeCurrencyAmount;
    light_core::npt(NativeCurrencyAmount::from_nau(units as i128))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_that_hangs_is_ended_in_time() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("solver-hang-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("provider");
        std::fs::write(&script, "#!/bin/sh\nread l\nsleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::env::set_var("SOLVER_PROVIDER_CALL_SECS", "1");
        let provider = Provider { binary: script, data: dir.clone(), network: "neptune-regtest".into(), config: String::new() };
        let started = std::time::Instant::now();
        let err = provider.call("htlc_spent", json!({})).unwrap_err().to_string();
        assert!(err.contains("no answer within"), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "ended, not waited for");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
