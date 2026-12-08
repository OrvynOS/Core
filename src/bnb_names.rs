//! .bnb names (SPACE ID's BNB Name Service) on BNB Chain, as a person's Orvyn ID next to their Agent ID.
//! A name's NFT is in SPACE ID's .bnb registrar: token id `uint256(keccak256(label))`, `ownerOf` the
//! holder (it reverts for a name that was never registered) and `nameExpires` when it lapses.
//! Checked on chain (2026-12-06): spaceid.bnb and binance.bnb resolve there; an unknown name reverts.

use alloy::primitives::{keccak256, Address, U256};
use alloy::sol;

use crate::error::{Error, Result};
use crate::evm;

sol! {
    #[sol(rpc)]
    interface IBnbRegistrar {
        function ownerOf(uint256 tokenId) view returns (address);
        function nameExpires(uint256 id) view returns (uint256);
    }
}

/// SPACE ID's .bnb registrar on BNB Chain.
pub fn registrar() -> Address {
    std::env::var("ORVYN_BNB_REGISTRAR").ok().and_then(|v| v.trim().parse().ok()).unwrap_or_else(|| "0xE3b1D32e43Ce8d658368e2CBFF95D57Ef39Be8a6".parse().expect("registrar"))
}

pub fn is_name(name: &str) -> bool {
    name.ends_with(".bnb")
}

/// "alice.bnb" or " Alice.BNB " → "alice.bnb"; None if it isn't a name Orvyn takes (no subnames).
pub fn name(input: &str) -> Option<String> {
    let n = input.trim().to_lowercase();
    let label = n.strip_suffix(".bnb")?;
    let ok = (3..=63).contains(&label.len()) && label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') && !label.starts_with('-') && !label.ends_with('-');
    ok.then_some(n)
}

/// The wallet that holds `alice.bnb` now: None if it was never registered or has expired. RPC
/// failures are errors, so an outage is never mistaken for "nobody".
pub async fn owner(name: &str) -> Result<Option<Address>> {
    let label = name.strip_suffix(".bnb").ok_or_else(|| Error::invalid("not a .bnb name"))?;
    let id = U256::from_be_bytes(keccak256(label.as_bytes()).0);
    let r = IBnbRegistrar::new(registrar(), evm::bsc());
    let expires = tokio::time::timeout(std::time::Duration::from_secs(10), async { r.nameExpires(id).call().await })
        .await
        .map_err(|_| Error::unavailable("BNB Chain isn't answering right now. Try again in a minute."))?
        .map_err(evm::rpc_error)?;
    if expires <= U256::from(chrono::Utc::now().timestamp() as u64) {
        return Ok(None);
    }
    match r.ownerOf(id).call().await {
        Ok(o) => Ok(Some(o)),
        Err(e) if e.to_string().to_lowercase().contains("revert") => Ok(None),
        Err(e) => Err(evm::rpc_error(e)),
    }
}
