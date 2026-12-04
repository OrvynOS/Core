//! Where trading isn't offered. Aster restricts some regions, so Orvyn doesn't let people there set
//! up trading, open trades or start copying (closing is always allowed, so nobody is stuck).
//!
//! Two checks: the country of the request's IP address, from DB-IP's free country database
//! (downloaded by Orvyn, so nobody's address is sent anywhere; "IP Geolocation by DB-IP", CC BY 4.0),
//! and the person's own declaration when they set up. A VPN can hide a location; the declaration is
//! theirs to keep.
//!
//! The list is ORVYN_TRADING_BLOCKED_COUNTRIES (ISO codes, comma-separated), by default the US and
//! the UK, which Aster names, and the countries under comprehensive sanctions.

use std::io::Read;
use std::net::IpAddr;
use std::sync::LazyLock;

use crate::error::{Error, Result};

const DEFAULT_BLOCKED: &str = "US,GB,CU,IR,KP,SY";

pub fn blocked() -> Vec<String> {
    std::env::var("ORVYN_TRADING_BLOCKED_COUNTRIES")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_BLOCKED.into())
        .split(',')
        .map(|c| c.trim().to_uppercase())
        .filter(|c| c.len() == 2)
        .collect()
}

fn name(code: &str) -> String {
    match code {
        "US" => "the United States".into(),
        "GB" => "the United Kingdom".into(),
        "CU" => "Cuba".into(),
        "IR" => "Iran".into(),
        "KP" => "North Korea".into(),
        "SY" => "Syria".into(),
        "FR" => "France".into(),
        "DE" => "Germany".into(),
        "CA" => "Canada".into(),
        "RU" => "Russia".into(),
        other => other.into(),
    }
}

static DB: LazyLock<tokio::sync::OnceCell<Option<maxminddb::Reader<Vec<u8>>>>> = LazyLock::new(tokio::sync::OnceCell::new);

async fn download() -> Option<Vec<u8>> {
    let cache = std::env::temp_dir().join("orvyn-dbip-country.mmdb");
    if let Ok(meta) = std::fs::metadata(&cache) {
        let fresh = meta.modified().ok().and_then(|m| m.elapsed().ok()).is_some_and(|age| age.as_secs() < 30 * 86_400);
        if fresh {
            if let Ok(bytes) = std::fs::read(&cache) {
                return Some(bytes);
            }
        }
    }
    let now = chrono::Utc::now();
    let last = now - chrono::Duration::days(28);
    for month in [now.format("%Y-%m").to_string(), last.format("%Y-%m").to_string()] {
        let url = std::env::var("ORVYN_GEOIP_URL").unwrap_or_else(|_| format!("https://download.db-ip.com/free/dbip-country-lite-{month}.mmdb.gz"));
        let Ok(res) = crate::http::client().get(&url).timeout(std::time::Duration::from_secs(60)).send().await else { continue };
        if !res.status().is_success() {
            continue;
        }
        let Ok(gz) = res.bytes().await else { continue };
        let mut out = Vec::new();
        if flate2::read::GzDecoder::new(&gz[..]).read_to_end(&mut out).is_ok() && !out.is_empty() {
            let _ = std::fs::write(&cache, &out);
            return Some(out);
        }
    }
    None
}

async fn reader() -> Option<&'static maxminddb::Reader<Vec<u8>>> {
    DB.get_or_init(|| async {
        let bytes = download().await?;
        match maxminddb::Reader::from_source(bytes) {
            Ok(r) => Some(r),
            Err(e) => {
                eprintln!("[trading] geo database: {e}");
                None
            }
        }
    })
    .await
    .as_ref()
}

/// The ISO country of an IP address, if it's public and known.
pub async fn country(ip: &str) -> Option<String> {
    let ip: IpAddr = ip.trim().parse().ok()?;
    let public = match ip {
        IpAddr::V4(v) => !(v.is_private() || v.is_loopback() || v.is_link_local() || v.is_unspecified()),
        IpAddr::V6(v) => !(v.is_loopback() || v.is_unspecified() || (v.segments()[0] & 0xfe00) == 0xfc00),
    };
    if !public {
        return None;
    }
    let r = reader().await?;
    let c: maxminddb::geoip2::Country = r.lookup(ip).ok()?;
    c.country.and_then(|c| c.iso_code).map(|s| s.to_uppercase())
}

/// Refuse if the request comes from a country where trading isn't offered. When the location can't
/// be told (a private address, the database unavailable), the person's declaration stands.
pub async fn allow(ip: &str) -> Result<()> {
    let Some(code) = country(ip).await else { return Ok(()) };
    if blocked().contains(&code) {
        return Err(Error::forbidden(format!("Trading on Orvyn isn't available in {} (Aster, the exchange, doesn't serve it). Closing positions you already hold still works.", name(&code))));
    }
    Ok(())
}
