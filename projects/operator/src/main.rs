use anyhow::Result;

const USAGE: &str = concat!(
    "usage: qrab-operator <",
    "crd|",
    "image-crd|",
    "dashboard-update-policy>",
);

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.as_slice() == ["crd"] {
        println!(
            "{}",
            serde_json::to_string_pretty(&qrab_operator::api::crd())?
        );
        return Ok(());
    }
    if args.as_slice() == ["image-crd"] {
        println!(
            "{}",
            serde_json::to_string_pretty(&qrab_operator::image::crd())?
        );
        return Ok(());
    }
    if args.as_slice() == ["dashboard-update-policy"] {
        println!(
            "{}",
            serde_json::to_string_pretty(&qrab_operator::api::dashboard_update_policy())?
        );
        return Ok(());
    }
    anyhow::bail!(USAGE)
}
