//! Proving an Agent ID with the wallet that holds it. Binance's Agentic Wallet signs only EIP-712
//! structured data (with Developer Mode on, from the Binance App), never plain text, so this is
//! what it signs: what it agrees to (`action`), which Agent ID, its own address, who or what it's
//! for, a one-time nonce and the time. Orvyn never signs in to anyone's Agentic Wallet, and never
//! sees a QR code, pairing code or session: the wallet's owner, or their own agent, signs.
//!
//! The same typed data is what other wallets sign too (`eth_signTypedData_v4`).

use alloy::primitives::{Address, B256};
use serde_json::{json, Value};

use crate::error::{Error, Result};
use crate::evm;

/// How long a request to sign stays good.
pub const MAX_AGE_SECS: i64 = 30 * 60;

/// What the holder agrees to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Becomes a person's Orvyn ID. `target`: their Orvyn account (0x...).
    Account,
    /// Becomes an Orvyn agent's identity. `target`: the agent's id.
    Agent,
    /// Binds to an agent's wallet, which becomes an Orvyn agent. `target`: that wallet (0x...).
    Bind,
    /// Signs in to an app with Orvyn (OAuth). `target`: the app's client id.
    SignIn,
}

impl Action {
    pub fn text(self) -> &'static str {
        match self {
            Action::Account => "Link this Agent ID to my Orvyn account",
            Action::Agent => "Link this Agent ID to my Orvyn agent",
            Action::Bind => "Bind this Agent ID to my agent's wallet on Orvyn",
            Action::SignIn => "Sign in to this app with my Agent ID, through Orvyn",
        }
    }
}

/// One request to sign.
#[derive(Clone, Debug)]
pub struct Request {
    pub action: Action,
    /// "alice" (shown as alice.ai).
    pub label: String,
    /// The wallet that holds it (lowercase 0x...).
    pub holder: String,
    pub target: String,
    /// 32 bytes, hex without 0x.
    pub nonce: String,
    /// Unix seconds.
    pub issued_at: i64,
}

impl Request {
    pub fn new(action: Action, label: &str, holder: &str, target: &str) -> Self {
        Self { action, label: label.to_string(), holder: holder.to_lowercase(), target: target.to_string(), nonce: hex::encode(rand::random::<[u8; 32]>()), issued_at: chrono::Utc::now().timestamp() }
    }

    /// The EIP-712 typed data, as `eth_signTypedData_v4` and `baw sign-message` take it.
    pub fn typed_data(&self) -> Value {
        json!({
            "types": {
                "EIP712Domain": [
                    { "name": "name", "type": "string" },
                    { "name": "version", "type": "string" },
                    { "name": "chainId", "type": "uint256" },
                ],
                "OrvynAgentId": [
                    { "name": "action", "type": "string" },
                    { "name": "agentId", "type": "string" },
                    { "name": "holder", "type": "address" },
                    { "name": "target", "type": "string" },
                    { "name": "nonce", "type": "bytes32" },
                    { "name": "issuedAt", "type": "uint256" },
                ],
            },
            "primaryType": "OrvynAgentId",
            "domain": { "name": "Orvyn", "version": "1", "chainId": evm::BSC.chain_id },
            "message": {
                "action": self.action.text(),
                "agentId": crate::agentid::full_name(&self.label),
                "holder": self.holder,
                "target": self.target,
                "nonce": format!("0x{}", self.nonce),
                "issuedAt": self.issued_at.to_string(),
            },
        })
    }

    pub fn hash(&self) -> Result<B256> {
        let typed: alloy::dyn_abi::TypedData = serde_json::from_value(self.typed_data()).map_err(|e| Error::internal(format!("typed data: {e}")))?;
        typed.eip712_signing_hash().map_err(|e| Error::internal(format!("typed data: {e}")))
    }

    /// How to sign it: the typed data, and the same for Binance's Agentic Wallet (`baw`).
    pub fn to_sign(&self) -> Value {
        let typed = self.typed_data();
        // Binance checks params[0] is the wallet's own address: checksummed (EIP-55), as baw shows it
        let signer = self.holder.parse::<alloy::primitives::Address>().map(|a| a.to_checksum(None)).unwrap_or_else(|_| self.holder.clone());
        let rpc = json!({ "method": "eth_signTypedData_v4", "params": [signer, typed] });
        json!({
            "signer": self.holder,
            "typedData": typed,
            "message": typed.to_string(),
            "agenticWallet": {
                "needs": "Developer Mode on in the Binance App (Agentic Wallet > Settings > Developer Mode). Nothing moves: it's a signature, not a transaction.",
                "preview": format!("baw sign-message preview --binanceChainId 56 --signType EIP712 --message '{rpc}' --json"),
                "execute": "baw sign-message execute --requestId <requestId from preview> --json",
                "then": "Send back data.signature (and data.signatureRecovery if it's given).",
            },
        })
    }

    pub fn expired(&self) -> bool {
        let age = chrono::Utc::now().timestamp() - self.issued_at;
        !(-60..=MAX_AGE_SECS).contains(&age)
    }

    /// Who signed it, if it's `wallet`'s signature: checked like any wallet's, an EOA's or a smart
    /// wallet's (ERC-1271), on BNB Chain.
    pub async fn signed_by(&self, wallet: &str, signature: &str, recovery: Option<&str>) -> Result<bool> {
        let address: Address = evm::parse_address(wallet)?;
        let hash = self.hash()?;
        for sig in candidates(signature, recovery)? {
            if evm::sig::verify_hash_on(evm::BSC.key, address, hash, &sig).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Which of `wallets` signed it (an EOA's signature, recovered; no chain needed).
    pub fn recover(&self, signature: &str, recovery: Option<&str>) -> Result<Option<String>> {
        let hash = self.hash()?;
        Ok(candidates(signature, recovery)?.iter().find_map(|s| evm::sig::recover(hash, s)).map(|a| format!("{a:#x}")))
    }
}

/// A signature as wallets give it: 65 bytes hex (with or without 0x, v as 27/28 or 0/1), or 64
/// bytes with the recovery id beside it (Binance's `signature` + `signatureRecovery`), or without
/// one (both are tried). Longer ones (smart wallets) are passed on as they are.
pub fn candidates(signature: &str, recovery: Option<&str>) -> Result<Vec<Vec<u8>>> {
    let bad = || Error::invalid("signature: the wallet's signature, as hex");
    let mut sig = hex::decode(signature.trim().trim_start_matches("0x")).map_err(|_| bad())?;
    let v = |r: u8| if r < 27 { r + 27 } else { r };
    Ok(match sig.len() {
        65 => {
            sig[64] = v(sig[64]);
            vec![sig]
        }
        64 => {
            let given = recovery.map(str::trim).filter(|r| !r.is_empty()).map(|r| u8::from_str_radix(r.trim_start_matches("0x"), 16).map_err(|_| Error::invalid("signatureRecovery: 0 or 1")));
            match given {
                Some(r) => vec![[sig.as_slice(), &[v(r?)]].concat()],
                None => vec![[sig.as_slice(), &[27]].concat(), [sig.as_slice(), &[28]].concat()],
            }
        }
        n if n > 65 => vec![sig],
        _ => return Err(bad()),
    })
}

/// A request rebuilt from what a client sends back: the typed data's message, checked against
/// what it has to say. Only the nonce and time are taken from it.
pub fn from_signed(action: Action, label: &str, holder: &str, target: &str, sent: &str) -> Result<Request> {
    let v: Value = serde_json::from_str(sent).map_err(|_| Error::invalid("message: the typed data you were asked to sign, unchanged."))?;
    let m = if v["message"].is_object() { &v["message"] } else { &v };
    let nonce = m["nonce"].as_str().map(|n| n.trim_start_matches("0x").to_lowercase()).filter(|n| n.len() == 64 && n.chars().all(|c| c.is_ascii_hexdigit()));
    let issued = m["issuedAt"].as_str().and_then(|t| t.parse::<i64>().ok()).or_else(|| m["issuedAt"].as_i64());
    let (Some(nonce), Some(issued_at)) = (nonce, issued) else {
        return Err(Error::invalid("The signed message doesn't match. Start again."));
    };
    // Everything else is rebuilt from what Orvyn knows, so a signature of anything else won't check out.
    let r = Request { action, label: label.to_string(), holder: holder.to_lowercase(), target: target.to_string(), nonce, issued_at };
    if r.expired() {
        return Err(Error::invalid("The signature expired. Start again."));
    }
    Ok(r)
}
