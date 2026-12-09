//! Offline signed-manifest verification, strict JSON parsing, and private staging helpers.
//! Shared between the main application (`updates.rs`) and the offline `brotypist-updater` binary
//! so the updater helper links no HTTP/TLS/async runtime stack.
use crate::{
    update_install,
    update_keys::{APP_ID, PUBLISHER_PUBLIC_KEY, REPOSITORY},
};
use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{
    Deserialize, Serialize,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::Value;
use std::{
    collections::HashSet,
    fs::File,
    io::Write,
    path::Path,
};

pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;
pub const MAX_SIGNATURE_BYTES: usize = 128;
pub const MAX_PACKAGE_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_UNPACKED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const MAX_ARCHIVE_ENTRIES: usize = 20_000;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UpdateAsset {
    pub name: String,
    pub target: String,
    pub format: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateRelease {
    pub version: String,
    pub source_commit: String,
    pub assets: Vec<UpdateAsset>,
}

impl UpdateRelease {
    pub fn release_url(&self) -> Result<String> {
        version(&self.version)?;
        Ok(format!(
            "https://github.com/{REPOSITORY}/releases/tag/v{}",
            self.version
        ))
    }
}

pub(crate) fn version(text: &str) -> Result<[u32; 3]> {
    let parts: Vec<_> = text.split('.').collect();
    ensure!(
        parts.len() == 3,
        "The update version is not a supported stable version."
    );
    let mut result = [0; 3];
    for (i, part) in parts.into_iter().enumerate() {
        ensure!(
            !part.is_empty()
                && part.len() <= 9
                && part.bytes().all(|c| c.is_ascii_digit())
                && (part == "0" || !part.starts_with('0')),
            "The update version is not a supported stable version."
        );
        result[i] = part.parse()?;
    }
    Ok(result)
}

pub(crate) fn lower_hex(text: &str, count: usize) -> bool {
    text.len() == count
        && text
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

// serde_json::Value alone accepts last-key-wins objects. This visitor checks every
// object, including those nested inside arrays, before any schema deserialization.
struct StrictValue(Value);
impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct StrictVisitor;
        impl<'de> Visitor<'de> for StrictVisitor {
            type Value = StrictValue;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("JSON without duplicate fields")
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> std::result::Result<Self::Value, E> {
                Ok(StrictValue(v.into()))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
                Ok(StrictValue(v.into()))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
                Ok(StrictValue(v.into()))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> std::result::Result<Self::Value, E> {
                serde_json::Number::from_f64(v)
                    .map(|n| StrictValue(Value::Number(n)))
                    .ok_or_else(|| E::custom("nonfinite JSON number"))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(StrictValue(v.into()))
            }
            fn visit_string<E: de::Error>(self, v: String) -> std::result::Result<Self::Value, E> {
                Ok(StrictValue(v.into()))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(StrictValue(Value::Null))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(StrictValue(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut a: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(StrictValue(v)) = a.next_element()? {
                    out.push(v);
                }
                Ok(StrictValue(Value::Array(out)))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut a: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut out = serde_json::Map::new();
                while let Some((k, StrictValue(v))) = a.next_entry::<String, StrictValue>()? {
                    if out.insert(k, v).is_some() {
                        return Err(de::Error::custom("duplicate metadata field"));
                    }
                }
                Ok(StrictValue(Value::Object(out)))
            }
        }
        d.deserialize_any(StrictVisitor)
    }
}

pub(crate) fn strict_json(data: &[u8]) -> Result<Value> {
    Ok(serde_json::from_slice::<StrictValue>(data)?.0)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: u32,
    application: String,
    version: String,
    source_commit: String,
    assets: Vec<UpdateAsset>,
}

fn asset_suffix(target: &str, format: &str) -> Option<&'static str> {
    match (target, format) {
        ("macos-arm64", "zip") => Some("macos-arm64.zip"),
        ("macos-arm64", "dmg") => Some("macos-arm64.dmg"),
        ("linux-x86_64", "tar.gz") => Some("linux-amd64.tar.gz"),
        ("linux-x86_64", "deb") => Some("linux-amd64.deb"),
        _ => None,
    }
}

pub(crate) fn validate_asset(asset: &UpdateAsset, release: &str) -> Result<()> {
    let suffix = asset_suffix(&asset.target, &asset.format)
        .context("The update platform is unsupported.")?;
    ensure!(
        asset.name == format!("BroTypist-{release}-{suffix}"),
        "The update asset does not match its platform and version."
    );
    ensure!(
        asset.size > 0 && asset.size <= MAX_PACKAGE_BYTES && lower_hex(&asset.sha256, 64),
        "Invalid update package size or digest."
    );
    Ok(())
}

pub fn verify_manifest(data: &[u8], signature: &[u8]) -> Result<UpdateRelease> {
    let key: [u8; 32] = STANDARD
        .decode(PUBLISHER_PUBLIC_KEY)?
        .try_into()
        .map_err(|_| anyhow!("Invalid publisher identity."))?;
    verify_with_key(data, signature, &key)
}

pub(crate) fn verify_with_key(
    data: &[u8],
    signature: &[u8],
    key: &[u8; 32],
) -> Result<UpdateRelease> {
    ensure!(
        !data.is_empty()
            && data.len() <= MAX_MANIFEST_BYTES
            && !signature.is_empty()
            && signature.len() <= MAX_SIGNATURE_BYTES,
        "Update metadata exceeds its allowed bounds."
    );
    let first = signature
        .iter()
        .position(|c| *c != b'\r' && *c != b'\n')
        .unwrap_or(signature.len());
    let last = signature
        .iter()
        .rposition(|c| *c != b'\r' && *c != b'\n')
        .map_or(first, |i| i + 1);
    let encoded = &signature[first..last];
    let raw = STANDARD
        .decode(encoded)
        .context("The update publisher signature could not be verified.")?;
    let sig = Signature::from_slice(&raw).context("Invalid update signature length.")?;
    VerifyingKey::from_bytes(key)?
        .verify_strict(data, &sig)
        .context("The update publisher signature could not be verified.")?;
    let manifest: Manifest = serde_json::from_value(strict_json(data)?)?;
    ensure!(
        manifest.schema == 1 && manifest.application == APP_ID,
        "The update is not for this application or schema."
    );
    version(&manifest.version)?;
    ensure!(
        lower_hex(&manifest.source_commit, 40) && (1..=4).contains(&manifest.assets.len()),
        "Invalid release source or asset inventory."
    );
    let mut names = HashSet::new();
    for asset in &manifest.assets {
        validate_asset(asset, &manifest.version)?;
        ensure!(
            names.insert(&asset.name),
            "The signed update contains duplicate packages."
        );
    }
    Ok(UpdateRelease {
        version: manifest.version,
        source_commit: manifest.source_commit,
        assets: manifest.assets,
    })
}

#[cfg(test)]
pub(crate) fn verify_test_manifest(
    data: &[u8],
    signature: &[u8],
    key: &[u8; 32],
) -> Result<UpdateRelease> {
    verify_with_key(data, signature, key)
}

pub(crate) fn private_directory(path: &Path) -> Result<()> {
    update_install::no_symlink_components(path)?;
    crate::paths::private_directory(path)?;
    update_install::require_private_directory(path)
}

pub(crate) fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().context("Missing private staging parent.")?;
    update_install::no_symlink_components(path)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".update-record-")
        .tempfile_in(parent)?;
    temp.write_all(data)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}
