//! ENS names (`alice.eth`), on ENSv2 and ENSv1: who owns one is read from Ethereum, and ENSv2 (read
//! from its root registry) always decides which of the two to ask.
//!
//! - Registered in ENSv2 (new or upgraded): only its ENSv2 owner counts. ENSv1's record of an
//!   upgraded name is out of date, so it's never used, whatever it says.
//! - Reserved in ENSv2: it hasn't been upgraded, so its ENSv1 owner counts. That's the registration's
//!   owner or, if the NameWrapper holds it, the wrapped name's. ENSv1 has none once it expires.
//! - Anything else isn't registered, or has expired: nobody owns it.
//!
//! The owner isn't always the address a name points to. ENS's own contracts never count as one, so a
//! name can't be linked while it's being upgraded.
//!
//! Only names directly under .eth, in plain letters, numbers and hyphens: they don't change when ENS
//! normalises them (ENSIP-15), and can't be lookalikes written in other alphabets.

use std::time::Duration;

use alloy::primitives::{keccak256, Address, B256, U256};
use alloy::sol;

use crate::error::{Error, Result};
use crate::evm::{self, ETHEREUM};

/// ENSv2's root registry on Ethereum.
const ROOT: &str = "0x2553c09be6447beffdb86fa622ad41fb8f77a91e";
/// ENSv1 on Ethereum: the .eth registrations, and the contract that holds the wrapped ones.
const V1_REGISTRAR: &str = "0x57f1887a8bf19b14fc0df6fd9b2acc9af147ea85";
const V1_WRAPPER: &str = "0xd4416b13d2b3a9abae7acd5d6c2bbdbe25686401";
/// ENS contracts that hold ENSv1 names during and after an upgrade: the Graveyard, and the two
/// migration controllers (unlocked and locked).
const UPGRADES: [&str; 3] = ["0xda021a2c1c2f99574d861ef8c6fa745851beb7f6", "0xab821ca676cf2e0790fa273526a165cfa86aeb64", "0x3cea18620883a69ed349b23328a3b6302598e51a"];

/// A name's status in ENSv2's .eth registry.
const RESERVED: u8 = 1;
const REGISTERED: u8 = 2;

sol! {
    #[sol(rpc)]
    interface IEnsRegistry {
        function getSubregistry(string label) external view returns (address);
        function findOwner(string label) external view returns (address);
        function getStatus(uint256 anyId) external view returns (uint8);
    }
    /// ENSv1's registrar and NameWrapper.
    #[sol(rpc)]
    interface IEnsV1 {
        function ownerOf(uint256 id) external view returns (address);
    }
}

pub fn is_name(name: &str) -> bool {
    name.ends_with(".eth")
}

/// "alice.eth" or " Alice.ETH " → "alice.eth"; None if it isn't a name Orvyn takes.
pub fn name(input: &str) -> Option<String> {
    let n = input.trim().to_lowercase();
    let label = n.strip_suffix(".eth")?;
    let ok = (3..=63).contains(&label.len())
        && label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !label.starts_with('-')
        && !label.ends_with('-')
        // ENSIP-15 doesn't allow hyphens in the third and fourth places
        && label.get(2..4) != Some("--");
    ok.then_some(n)
}

/// keccak256("alice"): the name's id in ENSv1's registrar, and any of its ids in ENSv2.
fn label_hash(label: &str) -> B256 {
    keccak256(label.as_bytes())
}

/// The ENS namehash of `<label>.eth`: the name's id in the NameWrapper.
fn eth_node(label: &str) -> B256 {
    let join = |parent: B256, label: &str| keccak256([parent.as_slice(), label_hash(label).as_slice()].concat());
    join(join(B256::ZERO, "eth"), label)
}

async fn read<T>(call: impl std::future::IntoFuture<Output = std::result::Result<T, alloy::contract::Error>>) -> Result<T> {
    // ENSv2's reads don't revert for a name nobody owns, so any failure means "couldn't read it".
    match tokio::time::timeout(Duration::from_secs(10), call.into_future()).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(evm::rpc_error(e)),
        Err(_) => Err(Error::unavailable("Ethereum isn't answering right now. Try again in a minute.")),
    }
}

async fn registry() -> Result<Address> {
    let root = IEnsRegistry::new(evm::parse_address(ROOT)?, evm::provider(ETHEREUM.key)?);
    let eth = read(root.getSubregistry("eth".into()).call()).await?;
    if eth.is_zero() {
        return Err(Error::unavailable("Couldn't read ENS right now. Try again in a minute."));
    }
    Ok(eth)
}

/// A name's owner in ENSv1. Both contracts revert, or say zero, for a name that has expired.
async fn v1_owner(label: &str) -> Result<Option<Address>> {
    let ask = async |contract: &str, id: B256| {
        let c = IEnsV1::new(evm::parse_address(contract)?, evm::provider(ETHEREUM.key)?);
        let owner_of = c.ownerOf(U256::from_be_bytes(id.0));
        match tokio::time::timeout(Duration::from_secs(10), async { owner_of.call().await }).await {
            Ok(Ok(a)) => Ok((!a.is_zero()).then_some(a)),
            Ok(Err(e)) if e.to_string().to_lowercase().contains("revert") => Ok(None),
            Ok(Err(e)) => Err(evm::rpc_error(e)),
            Err(_) => Err(Error::unavailable("Ethereum isn't answering right now. Try again in a minute.")),
        }
    };
    let owner = ask(V1_REGISTRAR, label_hash(label)).await?;
    if owner.is_some_and(|o| format!("{o:#x}") == V1_WRAPPER) {
        return ask(V1_WRAPPER, eth_node(label)).await;
    }
    Ok(owner)
}

/// The wallet that owns a name. None if nobody does: it isn't registered, or it has expired. An
/// outage is an error, never "nobody".
pub async fn owner(name: &str) -> Result<Option<Address>> {
    let label = name.strip_suffix(".eth").ok_or_else(|| Error::invalid("Enter an ENS name like alice.eth."))?;
    let v2 = IEnsRegistry::new(registry().await?, evm::provider(ETHEREUM.key)?);
    let status = || async { read(v2.getStatus(U256::from_be_bytes(label_hash(label).0)).call()).await };
    let owner = match status().await? {
        REGISTERED => {
            let o = read(v2.findOwner(label.into()).call()).await?;
            (!o.is_zero()).then_some(o)
        }
        RESERVED => {
            let o = v1_owner(label).await?;
            // Upgraded while we were reading: ENSv1's answer may be from before that, so don't use it.
            if status().await? != RESERVED {
                return Err(Error::conflict(format!("{name} has just changed on ENS. Try again.")));
            }
            o
        }
        _ => None,
    };
    let ens = |o: &Address| {
        let o = format!("{o:#x}");
        o == V1_WRAPPER || UPGRADES.contains(&o.as_str())
    };
    Ok(owner.filter(|o| !ens(o)))
}

#[cfg(test)]
mod tests {
    use super::{eth_node, name};

    #[test]
    fn names_that_are_taken() {
        assert_eq!(name(" Alice.ETH ").as_deref(), Some("alice.eth"));
        assert_eq!(name("a-1.eth").as_deref(), Some("a-1.eth"));
        for bad in ["alice", "alice.ai", ".eth", "ab.eth", "pay.alice.eth", "-alice.eth", "alice-.eth", "ab--cd.eth", "al ice.eth", "al_ice.eth", "аlice.eth", "alice.eth.", "alicе.eth", "👻👻👻.eth"] {
            assert_eq!(name(bad), None, "{bad}");
        }
    }

    #[test]
    fn namehash_is_ens_s() {
        // from ENSIP-1
        assert_eq!(format!("{:#x}", eth_node("foo")), "0xde9b09fd7c5f901e23a3f19fecc54828e9c848539801e86591bd9801b019f84f");
    }
}
