//! Exercise the Unix npm symlink and both file swaps on the native CI host.
//! No external network or real Codex profile is used.

use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

async fn feed(replies: Vec<Vec<u8>>) -> String {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    tokio::spawn(async move {
        for body in replies {
            let (mut client, _) = server.accept().await.unwrap();
            let mut request = vec![0; 4096];
            assert_ne!(client.read(&mut request).await.unwrap(), 0);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            client.write_all(header.as_bytes()).await.unwrap();
            client.write_all(&body).await.unwrap();
        }
    });
    base
}

fn packages(v: &str, suffix: &str, target: &str) -> (Vec<u8>, Vec<u8>) {
    let wrapper = serde_json::json!({
        "name":PACKAGE, "version":v, "bin":{"codex":"bin/codex.js"},
        "optionalDependencies":{format!("{PACKAGE}-{suffix}"):format!("npm:{PACKAGE}@{v}-{suffix}")}
    });
    let package = serde_json::json!({"name":PACKAGE, "version":format!("{v}-{suffix}")});
    let layout = serde_json::json!({
        "layoutVersion":1, "variant":"codex","entrypoint":"bin/codex","target":target,"version":v
    });
    let script = format!("#!/bin/sh\necho 'codex-cli {v}'\n");
    let wrapper = tests::tgz(&[
        ("package/package.json", wrapper.to_string().as_bytes()),
        ("package/bin/codex.js", script.as_bytes()),
    ]);
    let cli = tests::tgz(&[
        ("package/package.json", package.to_string().as_bytes()),
        (
            &format!("package/vendor/{target}/codex-package.json"),
            layout.to_string().as_bytes(),
        ),
        (
            &format!("package/vendor/{target}/bin/codex"),
            script.as_bytes(),
        ),
    ]);
    (wrapper, cli)
}

#[tokio::test]
async fn global_npm_symlink_keeps_its_prefix_and_a_verified_complete_backup() {
    let tmp = tempfile::tempdir().unwrap();
    let prefix = tmp.path().canonicalize().unwrap();
    let root = prefix.join("lib/node_modules/@openai/codex");
    let launcher = prefix.join("bin/codex");
    let (suffix, target) = platform().unwrap();
    let (old_wrapper, old_cli) = packages("0.177.1", suffix, target);
    let path = prefix.join("package.tgz");
    fs::write(&path, old_wrapper).unwrap();
    extract(&path, &root).unwrap();
    fs::write(&path, old_cli).unwrap();
    extract(&path, &alias(&root, suffix)).unwrap();
    fs::create_dir(prefix.join("bin")).unwrap();
    assert!(Installation::detect(&root.join("bin/codex.js")).is_none());
    symlink("../lib/node_modules/@openai/codex/bin/codex.js", &launcher).unwrap();
    let installation = Installation::detect(&launcher).unwrap();
    assert_eq!(version(&launcher).await.unwrap(), "codex-cli 0.177.1");
    let (wrapper, binary) = packages("0.179.0", suffix, target);
    let archive = |body: &[u8]| Archive {
        path: "/package.tgz".into(),
        sha512: aws_lc_rs::digest::digest(&SHA512, body)
            .as_ref()
            .try_into()
            .unwrap(),
    };
    let plan = Plan {
        installation,
        version: "0.179.0".into(),
        wrapper: archive(&wrapper),
        binary: archive(&binary),
        registry: Registry {
            base: feed(vec![wrapper, binary]).await,
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
        },
    };
    plan.install().await.unwrap();
    assert!(launcher.is_symlink());
    assert_eq!(version(&launcher).await.unwrap(), "codex-cli 0.179.0");
    let backup = root
        .parent()
        .unwrap()
        .read_dir()
        .unwrap()
        .flatten()
        .find(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".cctg-codex-0.177.1-")
        })
        .unwrap()
        .path();
    assert_eq!(plan.installation.on_disk(&backup).await.unwrap(), "0.177.1");
    assert_eq!(
        plan.install().await,
        Err(State::Installed("0.179.0".into()))
    );
}

#[tokio::test]
async fn adapter_checks_the_build_before_replacing_an_open_file() {
    let tmp = tempfile::tempdir().unwrap();
    let exe = tmp.path().join("cctg");
    fs::write(&exe, "#!/bin/sh\necho old\n").unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    let before = crate::client::build_of(&exe).unwrap();
    let mut running = File::open(&exe).unwrap();
    let build = "b".repeat(40);
    let tag = "v0.2.15";
    let candidate = format!("#!/bin/sh\necho 'cctg 0.1.0 ({build})'\n").into_bytes();
    let sha = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &candidate);
    let sum: String = sha.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    let name = download::asset_name(tag, download::target().unwrap());
    let sums = format!("{sum}  {name}\n").into_bytes();
    let base = feed(vec![sums.clone(), candidate.clone(), sums, candidate]).await;
    let mut plan = super::super::Adapter {
        base,
        exe: exe.clone(),
        before: before.clone(),
        build: "c".repeat(40),
        tag: tag.into(),
        sum: sum.clone(),
    };
    assert_eq!(plan.install().await, Err(State::Failed));
    assert_eq!(crate::client::build_of(&exe).unwrap(), before);
    plan.build = build;
    plan.install().await.unwrap();
    assert_eq!(crate::client::build_of(&exe).unwrap(), sum);
    assert_eq!(plan.install().await, Err(State::Installed(tag.into())));
    assert_eq!(
        crate::client::build_of(&tmp.path().join("cctg.old")).unwrap(),
        before
    );
    let mut text = String::new();
    std::io::Read::read_to_string(&mut running, &mut text).unwrap();
    assert_eq!(text, "#!/bin/sh\necho old\n");
}
