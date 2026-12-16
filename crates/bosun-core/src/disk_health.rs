//! NVMe ve SATA/ATA sürücü sağlığı (SMART), rootsuz `udisksctl dump` üzerinden.
//!
//! Yalnızca okur; hata durumunda ya da UDisks2 yoksa boş liste döndürür.

use serde::{Deserialize, Serialize};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriveHealthStatus {
    Healthy,
    Warning,
    Critical,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DriveHealth {
    pub model: String,
    pub size_bytes: u64,
    pub kind: String,
    pub status: DriveHealthStatus,
    pub temp_c: Option<f32>,
    pub power_on_hours: Option<u64>,
    pub bad_sectors: Option<u64>,
    pub warning: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    None,
    Drive,
    Nvme,
    Ata,
}

#[derive(Default)]
struct RawDrive {
    has_drive: bool,
    has_nvme: bool,
    has_ata: bool,
    model: String,
    size_bytes: u64,
    rotation_rate: Option<u64>,
    optical: bool,
    removable: bool,
    warning: Option<String>,
    smart_failing: bool,
    attrs_failing: u64,
    bad_sectors: Option<u64>,
    power_on_hours: Option<u64>,
    temp_c: Option<f32>,
}

impl RawDrive {
    fn into_health(self) -> Option<DriveHealth> {
        if !self.has_drive || (!self.has_nvme && !self.has_ata) || self.optical || self.removable {
            return None;
        }
        let kind = if self.has_nvme {
            "NVMe".to_string()
        } else if self.rotation_rate.is_some_and(|r| r > 0) {
            "HDD".to_string()
        } else {
            "SSD".to_string()
        };
        let status = if self.smart_failing
            || self.warning.is_some()
            || self.attrs_failing > 0
            || self.temp_c.is_some_and(|t| t >= 75.0)
        {
            DriveHealthStatus::Critical
        } else if self.bad_sectors.is_some_and(|b| b > 0) || self.temp_c.is_some_and(|t| t >= 65.0)
        {
            DriveHealthStatus::Warning
        } else if self.temp_c.is_some()
            || self.power_on_hours.is_some()
            || self.bad_sectors == Some(0)
        {
            DriveHealthStatus::Healthy
        } else {
            DriveHealthStatus::Unknown
        };
        let model = if self.model.is_empty() {
            kind.clone()
        } else {
            self.model
        };
        Some(DriveHealth {
            model,
            size_bytes: self.size_bytes,
            kind,
            status,
            temp_c: self.temp_c,
            power_on_hours: self.power_on_hours,
            bad_sectors: self.bad_sectors,
            warning: self.warning,
        })
    }
}

pub fn parse_udisks_dump(text: &str) -> Vec<DriveHealth> {
    let mut out = Vec::new();
    let mut cur: Option<RawDrive> = None;
    let mut sec = Section::None;

    for line in text.lines() {
        let trimmed = line.trim();
        if !line.starts_with(' ') && trimmed.starts_with('/') {
            if let Some(d) = cur.take().and_then(RawDrive::into_health) {
                out.push(d);
            }
            if trimmed.starts_with("/org/freedesktop/UDisks2/drives/") {
                cur = Some(RawDrive::default());
            }
            sec = Section::None;
            continue;
        }
        let Some(ref mut drv) = cur else {
            continue;
        };
        if line.starts_with("  ") && !line.starts_with("    ") && trimmed.ends_with(':') {
            sec = match trimmed {
                "org.freedesktop.UDisks2.Drive:" => {
                    drv.has_drive = true;
                    Section::Drive
                }
                "org.freedesktop.UDisks2.NVMe.Controller:" => {
                    drv.has_nvme = true;
                    Section::Nvme
                }
                "org.freedesktop.UDisks2.Drive.Ata:" => {
                    drv.has_ata = true;
                    Section::Ata
                }
                _ => Section::None,
            };
            continue;
        }
        let Some((key, val)) = trimmed.split_once(':') else {
            continue;
        };
        let val = val.trim();
        match (sec, key.trim()) {
            (Section::Drive, "Model") => drv.model = val.to_string(),
            (Section::Drive, "Size") => {
                if let Ok(n) = val.parse::<u64>() {
                    drv.size_bytes = n;
                }
            }
            (Section::Drive, "RotationRate") => {
                drv.rotation_rate = val.parse::<u64>().ok();
            }
            (Section::Drive, "Optical") => drv.optical = val == "true",
            (Section::Drive, "Removable") => drv.removable = val == "true",
            (Section::Nvme, "SmartCriticalWarning") => {
                if !val.is_empty() && val != "[]" {
                    drv.warning = Some(val.to_string());
                }
            }
            (Section::Nvme, "SmartPowerOnHours") => {
                if let Ok(h) = val.parse::<u64>() {
                    drv.power_on_hours = Some(h);
                }
            }
            (Section::Nvme, "SmartTemperature") => {
                if let Ok(k) = val.parse::<f32>() {
                    if k > 200.0 {
                        drv.temp_c = Some((k - 273.15).round());
                    }
                }
            }
            (Section::Ata, "SmartFailing") => drv.smart_failing = val == "true",
            (Section::Ata, "SmartNumAttributesFailing") => {
                drv.attrs_failing = val.parse::<u64>().unwrap_or(0);
            }
            (Section::Ata, "SmartNumBadSectors") => {
                if let Ok(n) = val.parse::<i64>() {
                    if n >= 0 {
                        drv.bad_sectors = Some(n as u64);
                    }
                }
            }
            (Section::Ata, "SmartPowerOnSeconds") => {
                if let Ok(s) = val.parse::<u64>() {
                    drv.power_on_hours = Some(s / 3600);
                }
            }
            (Section::Ata, "SmartTemperature") => {
                if let Ok(k) = val.parse::<f32>() {
                    if k > 200.0 {
                        drv.temp_c = Some((k - 273.15).round());
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(d) = cur.and_then(RawDrive::into_health) {
        out.push(d);
    }
    out
}

pub fn collect() -> Vec<DriveHealth> {
    let Ok(out) = Command::new("udisksctl").arg("dump").output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_udisks_dump(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nvme_ata_and_skips_removable() {
        let dump = "\
/org/freedesktop/UDisks2/drives/NVMe_SSD:
  org.freedesktop.UDisks2.Drive:
    Model:                      PCIe-8 SSD 1TB
    Optical:                    false
    Removable:                  false
    RotationRate:               0
    Size:                       1024209543168
  org.freedesktop.UDisks2.NVMe.Controller:
    SmartCriticalWarning:               
    SmartPowerOnHours:                  15926
    SmartTemperature:                   315

/org/freedesktop/UDisks2/drives/SATA_HDD:
  org.freedesktop.UDisks2.Drive:
    Model:                      WDC WD20EZBX
    Optical:                    false
    Removable:                  false
    RotationRate:               7200
    Size:                       2000398934016
  org.freedesktop.UDisks2.Drive.Ata:
    SmartFailing:               false
    SmartNumAttributesFailing:  0
    SmartNumBadSectors:         3
    SmartPowerOnSeconds:        36000
    SmartTemperature:           310.15

/org/freedesktop/UDisks2/drives/USB_Stick:
  org.freedesktop.UDisks2.Drive:
    Model:                      SanDisk Ultra
    Optical:                    false
    Removable:                  true
    Size:                       32000000000
  org.freedesktop.UDisks2.Drive.Ata:
    SmartTemperature:           300

/org/freedesktop/UDisks2/drives/Failing_NVMe:
  org.freedesktop.UDisks2.Drive:
    Model:                      Old NVMe
    Optical:                    false
    Removable:                  false
    Size:                       512000000000
  org.freedesktop.UDisks2.NVMe.Controller:
    SmartCriticalWarning:       spare_below_threshold
    SmartPowerOnHours:          20000
    SmartTemperature:           355
";
        let drives = parse_udisks_dump(dump);
        assert_eq!(drives.len(), 3);

        assert_eq!(drives[0].model, "PCIe-8 SSD 1TB");
        assert_eq!(drives[0].kind, "NVMe");
        assert_eq!(drives[0].status, DriveHealthStatus::Healthy);
        assert_eq!(drives[0].temp_c, Some(42.0));
        assert_eq!(drives[0].power_on_hours, Some(15926));

        assert_eq!(drives[1].kind, "HDD");
        assert_eq!(drives[1].status, DriveHealthStatus::Warning);
        assert_eq!(drives[1].bad_sectors, Some(3));
        assert_eq!(drives[1].power_on_hours, Some(10));
        assert_eq!(drives[1].temp_c, Some(37.0));

        assert_eq!(drives[2].model, "Old NVMe");
        assert_eq!(drives[2].status, DriveHealthStatus::Critical);
        assert_eq!(drives[2].warning.as_deref(), Some("spare_below_threshold"));
    }
}
