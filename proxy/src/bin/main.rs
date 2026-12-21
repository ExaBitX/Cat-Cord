use std::{net::SocketAddr, path::PathBuf};

use catcord_proxy::{BoxError, Proxy, ProxyConfig};

const USAGE: &str = "\
catcord-proxy - local HTTPS MITM proxy for Discord message bodies

USAGE:
    catcord-proxy [OPTIONS]

OPTIONS:
    -p, --port <PORT>        Loopback port to listen on (default: 8080)
        --data-dir <DIR>     Where ca.pem/ca.key live (default: ./catcord-proxy-data)
        --intercept <HOST>   Intercept CONNECTs to HOST (repeatable; default: none)
        --list-transforms     Print the available transforms as JSON
    -h, --help               Show this help
";

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let mut port: u16 = 8080;
    let mut data_dir = PathBuf::from("catcord-proxy-data");
    let mut intercept = Vec::new();

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-p" | "--port" => {
                port = args
                    .next()
                    .ok_or("--port needs a value")?
                    .parse()
                    .map_err(|_| "--port must be a number")?;
            }
            "--data-dir" => {
                data_dir = PathBuf::from(args.next().ok_or("--data-dir needs a value")?)
            }
            "--intercept" => intercept.push(args.next().ok_or("--intercept needs a host")?),
            "--list-transforms" => {
                let list: Vec<serde_json::Value> = catcord_proxy::TRANSFORMS
                    .iter()
                    .map(|(id, description)| serde_json::json!({ "id": id, "description": description }))
                    .collect();
                println!("{}", serde_json::to_string_pretty(&list)?);
                return Ok(());
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}\n\n{USAGE}").into()),
        }
    }

    // transforms.conf in the data dir turns on proxy transforms without
    // exporting env vars by hand (explicit env vars still win).
    if let Ok(text) = std::fs::read_to_string(data_dir.join("transforms.conf")) {
        for (key, value) in catcord_proxy::transforms_from_conf(&text) {
            if std::env::var_os(key).is_none() {
                std::env::set_var(key, value);
            }
        }
    }

    let config = ProxyConfig {
        listen_addr: SocketAddr::from(([127, 0, 0, 1], port)),
        intercept_hosts: intercept,
        ..ProxyConfig::new(&data_dir)
    };

    let proxy = Proxy::start(config).await?;
    println!("listening on http://{}", proxy.local_addr());
    println!("CA certificate: {}", data_dir.join("ca.pem").display());
    println!(
        "CA private key: {} (mode 0600)",
        data_dir.join("ca.key").display()
    );
    println!("press Ctrl-C to stop");

    tokio::signal::ctrl_c().await?;
    Ok(())
}
