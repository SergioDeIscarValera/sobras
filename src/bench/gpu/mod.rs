//! Measures every graphics card that has a Vulkan driver: NVIDIA, AMD and
//! Intel, on Linux and Windows, with the same shaders.

mod session;

use std::ffi::CStr;

use ash::{Entry, Instance, ext, khr, vk};

use crate::Result;
use crate::report::Gpu;
use session::Session;

const FLOPS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/flops.spv"));
const READ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/read.spv"));

/// Of `flops.wgsl`: 128 invocations in a group, 65536 operations in each.
const GROUP_FLOPS: f64 = 128.0 * 65536.0;
const FLOPS_GROUPS: u32 = 1024;
/// Of `read.wgsl`: what one group reads.
const GROUP_BYTES: u64 = 128 * 1024;
const LARGEST_READ: u64 = 512 << 20;

/// Counts processors that pretend to be a graphics card, to test without one.
const SOFTWARE: &str = "SOBRAS_SOFTWARE_GPU";

struct Card {
    handle: vk::PhysicalDevice,
    properties: vk::PhysicalDeviceProperties,
    driver_id: vk::DriverId,
    driver: String,
}

impl Card {
    fn name(&self) -> String {
        self.properties.device_name_as_c_str().unwrap_or(c"unknown").to_string_lossy().into()
    }

    fn is_same_hardware(&self, other: &Self) -> bool {
        (self.properties.vendor_id, self.properties.device_id)
            == (other.properties.vendor_id, other.properties.device_id)
    }
}

fn cards(instance: &Instance) -> Result<Vec<Card>> {
    // SAFETY: the instance is alive, and the handles come from it.
    let handles = unsafe { instance.enumerate_physical_devices()? };
    let cards = handles.into_iter().map(|handle| {
        let mut driver = vk::PhysicalDeviceDriverProperties::default();
        let mut all = vk::PhysicalDeviceProperties2::default().push_next(&mut driver);
        // SAFETY: as above. A device older than Vulkan 1.2 leaves the driver empty.
        unsafe { instance.get_physical_device_properties2(handle, &mut all) };
        let properties = all.properties;
        let text = |text: std::result::Result<&CStr, _>| {
            text.unwrap_or_default().to_string_lossy().into_owned()
        };
        Card {
            handle,
            properties,
            driver_id: driver.driver_id,
            driver: format!(
                "{} {}",
                text(driver.driver_name_as_c_str()),
                text(driver.driver_info_as_c_str())
            )
            .trim()
            .into(),
        }
    });
    Ok(cards.collect())
}

/// Leaves out processors, and the second face that Windows gives to a card
/// when Vulkan also runs on top of Direct3D.
fn worth_measuring(cards: Vec<Card>, software: bool) -> Vec<Card> {
    let repeated = |card: &Card| {
        card.driver_id == vk::DriverId::MESA_DOZEN
            && cards
                .iter()
                .any(|other| other.driver_id != card.driver_id && other.is_same_hardware(card))
    };
    let keep: Vec<bool> = cards
        .iter()
        .map(|card| {
            let is_software = card.properties.device_type == vk::PhysicalDeviceType::CPU;
            is_software == software && !repeated(card)
        })
        .collect();
    cards.into_iter().zip(keep).filter_map(|(card, keep)| keep.then_some(card)).collect()
}

fn measure_card(instance: &Instance, card: &Card) -> Result<Gpu> {
    if card.properties.api_version < vk::API_VERSION_1_1 {
        return Err("its driver is older than Vulkan 1.1".into());
    }
    let mut half = vk::PhysicalDeviceShaderFloat16Int8Features::default();
    let mut features = vk::PhysicalDeviceFeatures2::default().push_next(&mut half);
    // SAFETY: the instance is alive and the card comes from it.
    let (memory, extensions) = unsafe {
        instance.get_physical_device_features2(card.handle, &mut features);
        (
            instance.get_physical_device_memory_properties(card.handle),
            instance.enumerate_device_extension_properties(card.handle)?,
        )
    };
    let has = |name| extensions.iter().any(|known| known.extension_name_as_c_str() == Ok(name));
    let own = |heap: &&vk::MemoryHeap| heap.flags.contains(vk::MemoryHeapFlags::DEVICE_LOCAL);
    let heaps = memory.memory_heaps_as_slice().iter().filter(own).map(|heap| heap.size);
    let largest_heap = heaps.clone().max().ok_or("it has no memory of its own")?;

    let mut session = Session::open(instance, card.handle, memory)?;
    let flops = session.kernel(FLOPS, None)?;
    let gflops = session.rate(&flops, FLOPS_GROUPS, GROUP_FLOPS)? / 1e9;

    let limit = u64::from(card.properties.limits.max_storage_buffer_range);
    let groups = LARGEST_READ.min(limit).min(largest_heap / 4) / GROUP_BYTES;
    let read = session.kernel(READ, Some(groups * GROUP_BYTES))?;
    let read_gb_s = session.rate(&read, groups as u32, GROUP_BYTES as f64)? / 1e9;

    Ok(Gpu {
        name: card.name(),
        kind: match card.properties.device_type {
            vk::PhysicalDeviceType::DISCRETE_GPU => "discrete",
            vk::PhysicalDeviceType::INTEGRATED_GPU => "integrated",
            vk::PhysicalDeviceType::VIRTUAL_GPU => "virtual",
            vk::PhysicalDeviceType::CPU => "software",
            _ => "other",
        }
        .into(),
        driver: card.driver.clone(),
        memory_bytes: heaps.sum(),
        gflops,
        read_gb_s,
        half_floats: half.shader_float16 == vk::TRUE,
        matrix_units: has(khr::cooperative_matrix::NAME),
    })
}

fn measure_all(software: bool, missing: &mut Vec<String>) -> Result<Vec<Gpu>> {
    // SAFETY: the library is the Vulkan loader of the system, or it fails.
    let entry = unsafe { Entry::load() }.map_err(|_| "there is no Vulkan driver")?;
    let application = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
    let options = vk::InstanceCreateInfo::default().application_info(&application);
    // SAFETY: the options outlive the call, and the entry outlives the instance.
    let instance = unsafe { entry.create_instance(&options, None) }
        .map_err(|error| format!("Vulkan did not start: {error}"))?;
    let measured = cards(&instance).map(|cards| {
        let mut gpus = Vec::new();
        for card in worth_measuring(cards, software) {
            match measure_card(&instance, &card) {
                Ok(gpu) => gpus.push(gpu),
                Err(error) => missing.push(format!("graphics: {}: {error}", card.name())),
            }
        }
        gpus
    });
    // SAFETY: every session made from it is closed.
    unsafe { instance.destroy_instance(None) };
    measured
}

/// Lends the cards of this machine, open to work with them.
pub fn with_cards<T>(
    work: impl FnOnce(&Instance, Vec<(vk::PhysicalDevice, String)>) -> Result<T>,
) -> Result<T> {
    // SAFETY: the library is the Vulkan loader of the system, or it fails.
    let entry = unsafe { Entry::load() }.map_err(|_| "there is no Vulkan driver")?;
    let application = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
    let options = vk::InstanceCreateInfo::default().application_info(&application);
    // SAFETY: the options outlive the call, and the entry outlives the instance.
    let instance = unsafe { entry.create_instance(&options, None) }
        .map_err(|error| format!("Vulkan did not start: {error}"))?;
    let software = std::env::var_os(SOFTWARE).is_some();
    let done = cards(&instance).and_then(|cards| {
        let cards = worth_measuring(cards, software).into_iter();
        let old = |card: &Card| card.properties.api_version < vk::API_VERSION_1_2;
        work(
            &instance,
            cards.filter(|card| !old(card)).map(|card| (card.handle, card.name())).collect(),
        )
    });
    // SAFETY: whoever had the cards closed what they opened.
    unsafe { instance.destroy_instance(None) };
    done
}

/// The memory of each card that has its own, and how much of it is free.
pub fn memory() -> Vec<(u64, u64)> {
    // SAFETY: the library is the Vulkan loader of the system, or it fails.
    let Ok(entry) = (unsafe { Entry::load() }) else { return Vec::new() };
    let application = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
    let options = vk::InstanceCreateInfo::default().application_info(&application);
    // SAFETY: the options outlive the call, and the entry outlives the instance.
    let Ok(instance) = (unsafe { entry.create_instance(&options, None) }) else {
        return Vec::new();
    };
    let cards = worth_measuring(cards(&instance).unwrap_or_default(), false);
    let own = cards
        .iter()
        .filter(|card| card.properties.device_type == vk::PhysicalDeviceType::DISCRETE_GPU);
    let memory = own.filter_map(|card| {
        // SAFETY: the instance is alive and the card comes from it.
        let extensions =
            unsafe { instance.enumerate_device_extension_properties(card.handle) }.ok()?;
        let name = Ok(ext::memory_budget::NAME);
        extensions.iter().find(|known| known.extension_name_as_c_str() == name)?;
        let mut budget = vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();
        let mut all = vk::PhysicalDeviceMemoryProperties2::default().push_next(&mut budget);
        // SAFETY: as above, and the card knows how to fill the budget.
        unsafe { instance.get_physical_device_memory_properties2(card.handle, &mut all) };
        let heaps = all.memory_properties;
        let own = |heap: &vk::MemoryHeap| heap.flags.contains(vk::MemoryHeapFlags::DEVICE_LOCAL);
        let heaps = heaps.memory_heaps_as_slice().iter().zip(budget.heap_budget);
        // Some have a small window to the same memory, that would be counted twice.
        let largest = heaps.filter(|(heap, _)| own(heap)).max_by_key(|(heap, _)| heap.size)?;
        Some((largest.0.size, largest.1.min(largest.0.size)))
    });
    let memory = memory.collect();
    // SAFETY: nothing made from it is alive.
    unsafe { instance.destroy_instance(None) };
    memory
}

pub fn measure(missing: &mut Vec<String>) -> Vec<Gpu> {
    let software = std::env::var_os(SOFTWARE).is_some();
    let gpus = measure_all(software, missing).unwrap_or_else(|error| {
        missing.push(format!("graphics: {error}"));
        Vec::new()
    });
    if gpus.is_empty() && missing.iter().all(|line| !line.starts_with("graphics")) {
        missing.push("graphics: no card has a Vulkan driver".into());
    }
    gpus
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(device_id: u32, driver_id: vk::DriverId, kind: vk::PhysicalDeviceType) -> Card {
        Card {
            handle: vk::PhysicalDevice::null(),
            properties: vk::PhysicalDeviceProperties {
                device_id,
                device_type: kind,
                ..Default::default()
            },
            driver_id,
            driver: String::new(),
        }
    }

    #[test]
    fn counts_twin_cards_twice_and_one_card_once() {
        use vk::{DriverId as Driver, PhysicalDeviceType as Kind};
        let cards = vec![
            card(1, Driver::NVIDIA_PROPRIETARY, Kind::DISCRETE_GPU),
            card(1, Driver::NVIDIA_PROPRIETARY, Kind::DISCRETE_GPU),
            card(1, Driver::MESA_DOZEN, Kind::DISCRETE_GPU),
            card(2, Driver::MESA_DOZEN, Kind::INTEGRATED_GPU),
            card(3, Driver::MESA_LLVMPIPE, Kind::CPU),
        ];
        let kept: Vec<_> = worth_measuring(cards, false)
            .iter()
            .map(|card| (card.properties.device_id, card.driver_id))
            .collect();
        let nvidia = (1, Driver::NVIDIA_PROPRIETARY);
        assert_eq!(kept, [nvidia, nvidia, (2, Driver::MESA_DOZEN)]);
    }
}
