use super::*;

fn digest(character: char) -> String {
    format!("sha256:{}", character.to_string().repeat(64))
}

fn image(digest: &str, platform: &str) -> serde_json::Value {
    let mut parts = platform.split('/');
    let mut platform = serde_json::json!({
        "os": parts.next().unwrap_or_default(),
        "architecture": parts.next().unwrap_or_default(),
    });
    if let Some(variant) = parts.next() {
        platform["variant"] = variant.into();
    }
    serde_json::json!({
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "digest": digest,
        "size": 551,
        "platform": platform,
    })
}

fn attestation(digest: &str, subject: &str) -> serde_json::Value {
    serde_json::json!({
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "digest": digest,
        "size": 840,
        "annotations": {
            "vnd.docker.reference.digest": subject,
            "vnd.docker.reference.type": "attestation-manifest",
        },
        "platform": {"architecture": "unknown", "os": "unknown"},
    })
}

fn index(manifests: &[serde_json::Value]) -> String {
    serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": manifests,
    })
    .to_string()
}

fn images(document: &str) -> Result<IndexedImages, String> {
    IndexedImages::parse(document)?.ok_or_else(|| "the index listed no image".to_owned())
}

#[test]
fn attestations_do_not_change_the_content_of_an_index() -> Result<(), String> {
    let amd64 = digest('a');
    let first = images(&index(&[
        image(&amd64, "linux/amd64"),
        attestation(&digest('1'), &amd64),
    ]))?;
    let second = images(&index(&[
        image(&amd64, "linux/amd64"),
        attestation(&digest('2'), &amd64),
    ]))?;
    let bare = images(&index(&[image(&amd64, "linux/amd64")]))?;
    assert_eq!(first, second);
    assert_eq!(first, bare);
    assert_eq!(first.content_tag(), second.content_tag());
    assert_eq!(
        first.content_tag(),
        "mm-content-7a31856a9a66fd0317fb1c2308e8c652"
    );
    Ok(())
}

#[test]
fn platform_order_does_not_change_the_content_of_an_index() -> Result<(), String> {
    let amd64 = image(&digest('a'), "linux/amd64");
    let arm64 = image(&digest('b'), "linux/arm64");
    let forward = images(&index(&[amd64.clone(), arm64.clone()]))?;
    let backward = images(&index(&[arm64, amd64.clone()]))?;
    assert_eq!(forward, backward);
    assert_eq!(forward.content_tag(), backward.content_tag());
    let single = images(&index(&[amd64]))?;
    assert_ne!(forward, single);
    assert_ne!(forward.content_tag(), single.content_tag());
    Ok(())
}

#[test]
fn platform_variant_and_digest_are_part_of_the_content() -> Result<(), String> {
    let v7 = images(&index(&[image(&digest('c'), "linux/arm/v7")]))?;
    let v6 = images(&index(&[image(&digest('c'), "linux/arm/v6")]))?;
    let rebuilt = images(&index(&[image(&digest('d'), "linux/arm/v7")]))?;
    assert_ne!(v7, v6);
    assert_ne!(v7.content_tag(), v6.content_tag());
    assert_ne!(v7, rebuilt);
    assert_ne!(v7.content_tag(), rebuilt.content_tag());
    let tag = v7.content_tag();
    let key = tag.strip_prefix("mm-content-").ok_or("missing prefix")?;
    assert_eq!(key.len(), 32);
    assert!(
        key.bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    Ok(())
}

#[test]
fn only_an_index_with_valid_images_has_content() {
    let manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {"digest": digest('e')},
        "layers": [],
    })
    .to_string();
    assert_eq!(IndexedImages::parse(&manifest), Ok(None));
    assert_eq!(
        IndexedImages::parse(&index(&[attestation(&digest('1'), &digest('a'))])),
        Ok(None)
    );
    assert!(IndexedImages::parse("not json").is_err());
    assert!(IndexedImages::parse(&index(&[image("sha256:short", "linux/amd64")])).is_err());
}

#[test]
fn a_manifest_digest_is_the_sha256_of_its_exact_bytes() {
    assert_eq!(
        manifest_digest("{}"),
        "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
    );
    assert_ne!(manifest_digest("{}"), manifest_digest("{}\n"));
}
