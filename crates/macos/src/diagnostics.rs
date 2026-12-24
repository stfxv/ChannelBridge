//! Read-only control-path diagnostic access. Never opens a device or clears totals.
use crate::devices;
use channelbridge_contract::{DIAGNOSTICS_SELECTOR, DRIVER_IDENTITY_SELECTOR, DriverCounters};
use channelbridge_hal_abi::ObjectId;
use std::error::Error;

pub fn read_target_driver() -> Result<DriverCounters, Box<dyn Error>> {
    read_driver(target_device()?)
}
pub fn read_target_driver_identity() -> Result<String, Box<dyn Error>> {
    read_driver_identity(target_device()?)
}
pub(crate) fn read_driver(device: ObjectId) -> Result<DriverCounters, Box<dyn Error>> {
    let bytes = devices::data(device, DIAGNOSTICS_SELECTOR, 48)?;
    Ok(DriverCounters::decode(&bytes)?)
}
pub(crate) fn read_driver_identity(device: ObjectId) -> Result<String, Box<dyn Error>> {
    decode_identity(devices::text(device, DRIVER_IDENTITY_SELECTOR)?.as_bytes())
}
fn decode_identity(bytes: &[u8]) -> Result<String, Box<dyn Error>> {
    if bytes.is_empty()
        || bytes.len() > channelbridge_contract::DRIVER_IDENTITY_MAX_BYTES
        || !bytes.iter().all(u8::is_ascii_graphic)
    {
        return Err("invalid live driver package identity".into());
    }
    Ok(std::str::from_utf8(bytes)?.to_owned())
}
fn target_device() -> Result<ObjectId, Box<dyn Error>> {
    let inventory = devices::list()?;
    let device = devices::find(&inventory, channelbridge_contract::DEPLOYMENT.device_uid)?;
    Ok(device.id)
}
#[cfg(test)]
mod tests {
    #[test]
    fn identity_is_bounded_non_nul_ascii_and_preserves_prerelease() {
        assert_eq!(
            super::decode_identity(b"0.5.0-alpha.1+build.2").expect(
                "fixture is a nonempty UTF-8 package version within the identity size limit"
            ),
            "0.5.0-alpha.1+build.2"
        );
        for bytes in [b"".as_slice(), b"1.0\0", b"1.0\n", &[255], &[b'a'; 65]] {
            assert!(super::decode_identity(bytes).is_err());
        }
    }
}
