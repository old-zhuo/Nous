//! Negotiate each Host feature independently of release numbering. This
//! runs only after the Host has answered a versioned Sync request.
use super::*;

pub(super) const PRODUCT: &str = "product:nous";

#[derive(Debug)]
pub(super) struct HostFeatures {
    pub directories: bool,
    pub personal: bool,
    pub atomic_upgrade: bool,
    pub exact_build: bool,
}

impl HostFeatures {
    pub fn read(reply: &Reply) -> Result<Self> {
        ensure!(
            reply.capabilities.iter().any(|cap| cap == PRODUCT),
            "Expected a Nous Host"
        );
        semver::Version::parse(&reply.host_version).context("Unknown Host version")?;
        let mut protocol = false;
        let mut personal = false;
        let mut directories = false;
        let mut atomic_upgrade = false;
        let mut build = false;
        for cap in &reply.capabilities {
            match cap.as_str() {
                "personal-v1" => personal = true,
                "project-directories-v2" => directories = true,
                "upgrade-shutdown-v1" => atomic_upgrade = true,
                concat!("build:", env!("NOUS_BUILD_ID")) => build = true,
                other => {
                    if let Some(wire) = other.strip_prefix("protocol:") {
                        ensure!(
                            wire == VERSION.to_string(),
                            "Unsupported Host protocol {wire}"
                        );
                        protocol = true;
                    }
                }
            }
        }
        ensure!(protocol, "Missing Host protocol");
        Ok(Self {
            directories,
            personal,
            atomic_upgrade,
            exact_build: personal
                && directories
                && atomic_upgrade
                && build
                && reply.host_version == release::PACKAGE,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unadvertised_features_remain_off_and_conflicting_protocols_fail() {
        let mut r = Reply {
            host_version: release::PACKAGE.into(),
            capabilities: vec![PRODUCT.into()],
            ..Default::default()
        };
        assert!(HostFeatures::read(&r).is_err());
        r.capabilities = vec![
            PRODUCT.into(),
            format!("protocol:{VERSION}"),
            "next-feature".into(),
        ];
        let f = HostFeatures::read(&r).unwrap();
        assert!(!f.personal && !f.directories && !f.atomic_upgrade && !f.exact_build);
        r.capabilities.extend([
            "personal-v1".into(),
            "project-directories-v2".into(),
            "upgrade-shutdown-v1".into(),
        ]);
        let f = HostFeatures::read(&r).unwrap();
        assert!(f.personal && f.directories && f.atomic_upgrade && !f.exact_build);
        r.capabilities.push("protocol:9999".into());
        assert!(HostFeatures::read(&r).is_err());
    }
    #[test]
    fn another_product_cannot_trigger_automatic_shutdown() {
        let r = Reply {
            host_version: release::PACKAGE.into(),
            capabilities: vec![format!("protocol:{VERSION}"), "upgrade-shutdown-v1".into()],
            ..Default::default()
        };
        assert!(HostFeatures::read(&r).is_err());
    }
}
