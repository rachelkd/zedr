use anyhow::{Context as _, Result, bail, ensure};
use github_releases::GithubReleaseAsset;
use http_client::{HttpClient, HttpRequestExt, Request, http::StatusCode};
use semver::Version;
use serde::{Deserialize, de::DeserializeOwned};
use smol::io::AsyncReadExt as _;
use std::{cmp::Ordering, time::Duration};

use crate::ReleaseAsset;

pub(super) const REPOSITORY: Option<&str> = option_env!("ZEDR_UPDATE_REPOSITORY");
const DMG: &str = "Zedr-arm64.dmg";

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<GithubReleaseAsset>,
}

#[derive(Deserialize)]
struct Comparison {
    status: String,
}

async fn github_get<T: DeserializeOwned>(client: &dyn HttpClient, url: &str) -> Result<Option<T>> {
    let request = Request::get(url)
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(15))
        .body(Default::default())?;
    let mut response = client.send(request).await?;
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    ensure!(
        response.status().is_success(),
        "GitHub returned {} for {url}",
        response.status()
    );
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).await?;
    Ok(Some(serde_json::from_slice(&body)?))
}

fn parse_tag(tag: &str) -> Result<(Version, &str)> {
    let (base, sha) = tag
        .strip_prefix('v')
        .and_then(|tag| tag.rsplit_once("-zedr."))
        .context("Invalid Zedr release tag")?;
    let version = Version::parse(base)?;
    ensure!(
        version.pre.is_empty()
            && version.build.is_empty()
            && sha.len() == 12
            && sha
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "Invalid Zedr release tag: {tag}"
    );
    Ok((version, sha))
}

pub(super) async fn available_update(
    repository: &str,
    client: &dyn HttpClient,
    installed_version: &Version,
    installed_sha: Option<&str>,
) -> Result<Option<(Version, ReleaseAsset)>> {
    let api = format!("https://api.github.com/repos/{repository}");
    let Some(release) = github_get::<Release>(client, &format!("{api}/releases/latest")).await?
    else {
        return Ok(None);
    };
    let (mut version, sha) = parse_tag(&release.tag_name)?;
    match version.cmp_precedence(installed_version) {
        Ordering::Less => return Ok(None),
        Ordering::Equal => {
            let Some(current_sha) = installed_sha else {
                return Ok(None);
            };
            if current_sha.starts_with(sha) {
                return Ok(None);
            }
            // Builds of other commits can share this version. Only install a descendant of the running build.
            let url = format!(
                "{api}/compare/{current_sha}...{}?per_page=1&page=2",
                release.tag_name
            );
            match github_get::<Comparison>(client, &url)
                .await?
                .as_ref()
                .map(|c| c.status.as_str())
            {
                Some("ahead") => {}
                None | Some("behind" | "identical" | "diverged") => return Ok(None),
                Some(status) => bail!("Unknown GitHub comparison status: {status}"),
            }
        }
        Ordering::Greater => {}
    }

    let asset = release
        .assets
        .into_iter()
        .find(|asset| asset.name == DMG)
        .context("Zedr release is missing its Apple Silicon disk image")?;
    let expected_url = format!(
        "https://github.com/{repository}/releases/download/{}/{DMG}",
        release.tag_name
    );
    ensure!(
        asset.browser_download_url == expected_url,
        "Unexpected Zedr disk image URL"
    );
    let digest = asset
        .digest
        .filter(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()))
        .context("Zedr disk image is missing its SHA-256 digest")?;
    version.build = semver::BuildMetadata::new(&format!("zedr.{sha}"))?;
    let asset = ReleaseAsset {
        version: version.to_string(),
        url: asset.browser_download_url,
        sha256: Some(digest),
    };
    Ok(Some((version, asset)))
}

#[cfg(target_os = "macos")]
pub(super) async fn install_bundle(
    source: &std::path::Path,
    destination: &std::path::Path,
) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use util::command::new_command;

    async fn verify(bundle: &std::path::Path) -> Result<()> {
        let result = new_command("/usr/bin/codesign")
            .args([
                "--verify",
                "--deep",
                "--strict",
                "-R=identifier \"com.rachelkd.zed-smooth\"",
            ])
            .arg(bundle)
            .output()
            .await?;
        ensure!(
            result.status.success(),
            "Invalid Zedr app at {}: {}",
            bundle.display(),
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(())
    }

    verify(destination).await?;
    let parent = destination
        .parent()
        .context("Missing Zedr installation directory")?;
    let temp = tempfile::Builder::new()
        .prefix(".zedr-update-")
        .tempdir_in(parent)?;
    let staged = temp.path().join("Zedr.app");
    let result = new_command("/usr/bin/ditto")
        .arg(source)
        .arg(&staged)
        .output()
        .await?;
    ensure!(
        result.status.success(),
        "Could not stage Zedr update: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    verify(&staged).await?;
    renameat_with(CWD, &staged, CWD, destination, RenameFlags::EXCHANGE)
        .context("Could not replace the installed Zedr app")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_client::{FakeHttpClient, Response};
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering as AtomicOrdering},
    };

    const REPO: &str = "rachelkd/zedr";
    const TAG: &str = "v1.31.1-zedr.abcdef012345";
    const INSTALLED_SHA: &str = "1111111111111111111111111111111111111111";
    const DOWNLOAD: &str = "https://github.com/rachelkd/zedr/releases/download/v1.31.1-zedr.abcdef012345/Zedr-arm64.dmg";

    fn release(digest: &str) -> serde_json::Value {
        json!({"tag_name": TAG, "assets": [{"name": DMG, "browser_download_url": DOWNLOAD, "digest": format!("sha256:{digest}")}]})
    }

    #[test]
    fn checks_commit_order_for_updates_with_the_same_version() {
        smol::block_on(async {
            for (version, installed, comparison, expected) in [
                ("1.31.0", None, None, true),
                ("1.30.0", None, None, true),
                ("1.32.0", None, None, false),
                (
                    "1.31.1+stable.1.abcdef012345",
                    Some("abcdef0123456789"),
                    None,
                    false,
                ),
                ("1.31.1", None, None, false),
                ("1.31.1", Some(INSTALLED_SHA), Some("ahead"), true),
                ("1.31.1", Some(INSTALLED_SHA), Some("behind"), false),
                ("1.31.1", Some(INSTALLED_SHA), Some("diverged"), false),
                ("1.31.1", Some(INSTALLED_SHA), Some("unpublished"), false),
            ] {
                let client = FakeHttpClient::create(move |req| async move {
                    assert_eq!(req.uri().host(), Some("api.github.com"));
                    let mut response = Response::builder();
                    let data = if req.uri().path() == "/repos/rachelkd/zedr/releases/latest" {
                        release(&"0".repeat(64))
                    } else {
                        assert_eq!(
                            req.uri().path(),
                            format!("/repos/{REPO}/compare/{INSTALLED_SHA}...{TAG}")
                        );
                        let status = comparison.expect("unexpected ancestry lookup");
                        if status == "unpublished" {
                            response = response.status(404);
                        }
                        json!({"status":status})
                    };
                    Ok(response.body(data.to_string().into())?)
                });
                let result = available_update(
                    REPO,
                    client.as_ref(),
                    &Version::parse(version).unwrap(),
                    installed,
                )
                .await
                .unwrap();
                assert_eq!(
                    result.is_some(),
                    expected,
                    "{version} {installed:?} {comparison:?}"
                );
            }
            let missing = FakeHttpClient::with_404_response();
            assert!(
                available_update(REPO, missing.as_ref(), &Version::new(1, 30, 0), None)
                    .await
                    .unwrap()
                    .is_none()
            );
        });
    }

    #[test]
    fn rejects_invalid_release_tags_and_assets() {
        for tag in [
            "v1.31.0",
            "v1.31.0-rc.1-zedr.abcdef012345",
            "v1.31.0-zedr.abc",
        ] {
            assert!(parse_tag(tag).is_err(), "{tag}");
        }
        for (field, value) in [
            ("digest", json!(null)),
            ("digest", json!("md5:abcd")),
            ("name", json!("Zed.dmg")),
            (
                "browser_download_url",
                json!("https://example.org/image.dmg"),
            ),
        ] {
            let mut invalid = release(&"0".repeat(64));
            invalid["assets"][0][field] = value;
            let client = FakeHttpClient::create(move |_| {
                let body = invalid.to_string();
                async move { Ok(Response::builder().body(body.into())?) }
            });
            assert!(
                smol::block_on(available_update(
                    REPO,
                    client.as_ref(),
                    &Version::new(1, 30, 0),
                    None
                ))
                .is_err(),
                "{field}"
            );
        }
    }

    #[gpui::test]
    async fn verifies_download_before_install_and_keeps_the_restart_ready(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::{AutoUpdateStatus, AutoUpdater, tests::InstallOverride};
        use gpui::AppContext as _;
        use sha2::{Digest, Sha256};
        use std::rc::Rc;

        cx.background_executor.allow_parking();
        let requests = Arc::new(AtomicUsize::new(0));
        let client = FakeHttpClient::create({
            let requests = requests.clone();
            move |req| {
                let requests = requests.clone();
                async move {
                    let body = match req.uri().to_string().as_str() {
                        "https://api.github.com/repos/rachelkd/zedr/releases/latest" => {
                            release(&format!("{:x}", Sha256::digest(b"verified image"))).to_string()
                        }
                        DOWNLOAD if requests.fetch_add(1, AtomicOrdering::SeqCst) == 0 => {
                            "damaged image".into()
                        }
                        DOWNLOAD => "verified image".into(),
                        url => panic!("Unexpected update request: {url}"),
                    };
                    Ok(Response::builder().body(body.into())?)
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("Zedr.app");
        let updater = cx.update(|cx| {
            settings::init(cx);
            let version = Version::new(1, 30, 0);
            release_channel::init_test(
                version.clone(),
                release_channel::ReleaseChannel::Stable,
                cx,
            );
            let client = client::Client::new(Arc::new(clock::FakeSystemClock::new()), client, cx);
            let dest = dest.clone();
            cx.set_global(InstallOverride(Rc::new(move |path, _| {
                std::fs::copy(path, &dest)?;
                Ok(Some(dest.clone()))
            })));
            cx.new(|cx| AutoUpdater::new(version, client, cx))
        });
        let mut app = cx.to_async();
        let err = AutoUpdater::update(updater.clone(), Some(REPO), &mut app)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("SHA-256"));
        assert!(!dest.exists());
        AutoUpdater::update(updater.clone(), Some(REPO), &mut app)
            .await
            .unwrap();
        AutoUpdater::update(updater.clone(), Some(REPO), &mut app)
            .await
            .unwrap();
        assert_eq!(
            updater.read_with(cx, |updater, _| updater.status()),
            AutoUpdateStatus::Updated {
                version: Version::parse("1.31.1+zedr.abcdef012345").unwrap()
            }
        );
        assert_eq!(requests.load(AtomicOrdering::SeqCst), 2);
        let restart = cx.expect_restart();
        cx.update(|cx| cx.restart());
        let (path, _) = restart.await.unwrap();
        assert_eq!(path.as_deref(), Some(dest.as_path()));
        assert_eq!(std::fs::read(dest).unwrap(), b"verified image");
    }
    #[cfg(target_os = "macos")]
    #[gpui::test]
    async fn installs_the_signed_disk_image_to_the_existing_app_path(
        cx: &mut gpui::TestAppContext,
    ) {
        use smol::process::Command;
        use std::{fs, path::Path};

        async fn make_app(path: &Path, id: &str, version: &str) {
            let contents = path.join("Contents");
            fs::create_dir_all(contents.join("MacOS")).unwrap();
            fs::copy("/usr/bin/true", contents.join("MacOS/zed")).unwrap();
            fs::write(
                contents.join("Info.plist"),
                format!(
                    r#"<plist version="1.0"><dict>
                <key>CFBundleIdentifier</key><string>{id}</string>
                <key>CFBundleExecutable</key><string>zed</string>
                <key>CFBundlePackageType</key><string>APPL</string>
                <key>CFBundleVersion</key><string>{version}</string>
                </dict></plist>"#
                ),
            )
            .unwrap();
            let signed = Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-"])
                .arg(path)
                .output()
                .await
                .unwrap();
            assert!(
                signed.status.success(),
                "{}",
                String::from_utf8_lossy(&signed.stderr)
            );
        }

        cx.background_executor.allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("My Editor.app");
        let stock = dir.path().join("Zed.app");
        let source = dir.path().join("image/Zedr.app");
        make_app(&installed, "com.rachelkd.zed-smooth", "1").await;
        make_app(&stock, "dev.zed.Zed", "1").await;
        make_app(&source, "com.rachelkd.zed-smooth", "2").await;
        let info = Path::new("Contents/Info.plist");
        let old = fs::read(installed.join(info)).unwrap();
        let original_stock = fs::read(stock.join(info)).unwrap();
        assert!(install_bundle(&stock, &installed).await.is_err());
        assert!(install_bundle(&source, &stock).await.is_err());
        assert_eq!(fs::read(installed.join(info)).unwrap(), old);
        assert_eq!(fs::read(stock.join(info)).unwrap(), original_stock);

        let dmg = dir.path().join(DMG);
        let built = Command::new("hdiutil")
            .args(["create", "-volname", "Zed", "-srcfolder"])
            .arg(source.parent().unwrap())
            .arg(&dmg)
            .output()
            .await
            .unwrap();
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );
        let installer = crate::InstallerDir::new().await.unwrap();
        let restart = crate::install_release_macos(
            &installer,
            &dmg,
            installed.clone(),
            &cx.background_executor,
            true,
        )
        .await
        .unwrap();
        assert_eq!(restart.as_ref(), Some(&installed));
        assert_eq!(
            fs::read(installed.join(info)).unwrap(),
            fs::read(source.join(info)).unwrap()
        );
        assert!(!installer.path().join("Zed").exists());
    }
}
