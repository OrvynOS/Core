//! Where trading isn't offered, with DB-IP's real country database (downloads it: run with
//! `cargo test --test geo -- --ignored`).
use orvyn_core::trading::geo;
use orvyn_core::Kind;

#[tokio::test]
#[ignore = "downloads DB-IP's country database"]
async fn blocks_restricted_countries_by_ip() {
    assert_eq!(geo::country("8.8.8.8").await.as_deref(), Some("US"));
    assert_eq!(geo::country("81.2.69.142").await.as_deref(), Some("GB"));
    assert_eq!(geo::country("10.0.0.1").await, None, "a private address says nothing");
    assert_eq!(geo::country("not an ip").await, None);
    assert_eq!(geo::allow("8.8.8.8").await.unwrap_err().kind, Kind::Forbidden, "the US is blocked");
    assert!(geo::allow("81.2.69.142").await.unwrap_err().message.contains("the United Kingdom"));
    let sg = geo::country("1.32.128.1").await;
    println!("1.32.128.1 is {sg:?}");
    assert!(geo::allow("1.32.128.1").await.is_ok(), "{sg:?} isn't blocked");
    assert!(geo::allow("10.0.0.1").await.is_ok(), "unknown: the declaration stands");
    assert_eq!(geo::blocked(), vec!["US", "GB", "CU", "IR", "KP", "SY"]);
}
