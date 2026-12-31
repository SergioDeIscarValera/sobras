//! Runs a kernel on a graphics card, with Vulkan. Two batches are always on
//! their way, so that the card does not wait for the processor.

use std::io::Cursor;
use std::time::{Duration, Instant};

use ash::{Device, Instance, vk};

use super::source::{Batch, GROUP, Kernel, WIDTH};
use crate::Result;

/// How long a batch should take. Windows resets a card that does not answer
/// for two seconds, and whoever uses the machine sees it stop.
const BATCH: f64 = 0.03;
/// With how many numbers it starts, and how much more it may take each time.
const FIRST: u64 = 1 << 12;
const GROWTH: f64 = 8.0;
const TIMEOUT: Duration = Duration::from_secs(60);

type Cleanup = Box<dyn FnOnce(&Device) + Send>;

/// Commands that are sent and waited for on their own.
#[derive(Clone, Copy)]
struct Slot {
    commands: vk::CommandBuffer,
    fence: vk::Fence,
    /// The numbers it is doing, if it is.
    count: u64,
}

pub struct Card {
    pub name: String,
    /// Whether it takes nothing from the processor: neither memory nor power.
    pub apart: bool,
    device: Device,
    queue: vk::Queue,
    slots: [Slot; 2],
    pipeline: vk::Pipeline,
    layout: vk::PipelineLayout,
    set: vk::DescriptorSet,
    totals: *const u8,
    cell: u64,
    /// Numbers a second, in the last batches.
    pub speed: f64,
    most: u64,
    cleanup: Vec<Cleanup>,
}

// SAFETY: the pointer is to memory that lives as long as the card, and only
// whoever has the card reads it.
unsafe impl Send for Card {}

impl Drop for Card {
    fn drop(&mut self) {
        // SAFETY: the card is idle, or lost, and nothing uses these objects again.
        unsafe {
            let _ = self.device.device_wait_idle();
            while let Some(destroy) = self.cleanup.pop() {
                destroy(&self.device);
            }
            self.device.destroy_device(None);
        }
    }
}

impl Card {
    pub fn open(
        instance: &Instance,
        physical: vk::PhysicalDevice,
        name: String,
        kernel: &Kernel,
    ) -> Result<Self> {
        let mut half = vk::PhysicalDeviceShaderFloat16Int8Features::default();
        let mut has = vk::PhysicalDeviceFeatures2::default().push_next(&mut half);
        // SAFETY: the instance is alive and the card comes from it.
        unsafe { instance.get_physical_device_features2(physical, &mut has) };
        let (int64, float64) = (has.features.shader_int64, has.features.shader_float64);
        if int64 == vk::FALSE {
            return Err("it has no numbers of 64 bits".into());
        }
        if kernel.uses_f64 && float64 == vk::FALSE {
            return Err("it has no f64".into());
        }
        if kernel.uses_f16 && half.shader_float16 == vk::FALSE {
            return Err("it has no f16".into());
        }
        let features = vk::PhysicalDeviceFeatures::default()
            .shader_int64(true)
            .shader_float64(kernel.uses_f64);
        let mut half =
            vk::PhysicalDeviceShaderFloat16Int8Features::default().shader_float16(kernel.uses_f16);
        // SAFETY: the card comes from the instance, and the options outlive the calls.
        let (device, family) = unsafe {
            let families = instance.get_physical_device_queue_family_properties(physical);
            let computes = |flags: vk::QueueFlags| flags.contains(vk::QueueFlags::COMPUTE);
            // One that does not draw, if there is any, or the screen would wait.
            let family = families
                .iter()
                .position(|family| {
                    let flags = family.queue_flags;
                    computes(flags) && !flags.contains(vk::QueueFlags::GRAPHICS)
                })
                .or_else(|| families.iter().position(|family| computes(family.queue_flags)))
                .ok_or("it cannot compute")? as u32;
            let queues = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(family)
                .queue_priorities(&[0.0])];
            let options = vk::DeviceCreateInfo::default()
                .queue_create_infos(&queues)
                .enabled_features(&features)
                .push_next(&mut half);
            (instance.create_device(physical, &options, None)?, family)
        };
        let idle = Slot { commands: vk::CommandBuffer::null(), fence: vk::Fence::null(), count: 0 };
        // SAFETY: the instance is alive and the card comes from it.
        let kind = unsafe { instance.get_physical_device_properties(physical) }.device_type;
        let mut card = Self {
            name,
            apart: kind == vk::PhysicalDeviceType::DISCRETE_GPU,
            // SAFETY: the device was made with one queue of this family.
            queue: unsafe { device.get_device_queue(family, 0) },
            device,
            slots: [idle; 2],
            pipeline: vk::Pipeline::null(),
            layout: vk::PipelineLayout::null(),
            set: vk::DescriptorSet::null(),
            totals: std::ptr::null(),
            cell: kernel.cell,
            speed: 0.0,
            most: FIRST,
            cleanup: Vec::new(),
        };
        // SAFETY: the instance is alive and the card comes from it.
        let kinds = unsafe { instance.get_physical_device_memory_properties(physical) };
        card.prepare(family, &kinds, kernel)?;
        Ok(card)
    }

    fn later(&mut self, destroy: impl FnOnce(&Device) + Send + 'static) {
        self.cleanup.push(Box::new(destroy));
    }

    fn prepare(
        &mut self,
        family: u32,
        kinds: &vk::PhysicalDeviceMemoryProperties,
        kernel: &Kernel,
    ) -> Result<()> {
        let device = self.device.clone();
        let words = ash::util::read_spv(&mut Cursor::new(bytes_of(&kernel.words)))?;
        let kind = vk::DescriptorType::STORAGE_BUFFER;
        let stage = vk::ShaderStageFlags::COMPUTE;
        // SAFETY: the device is alive, the options outlive the calls, and naga
        // validated the shader, whose only binding is this buffer.
        unsafe {
            let options = vk::CommandPoolCreateInfo::default()
                .queue_family_index(family)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
            let pool = device.create_command_pool(&options, None)?;
            self.later(move |device| device.destroy_command_pool(pool, None));
            let options =
                vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(2);
            let commands = device.allocate_command_buffers(&options)?;
            for (at, commands) in commands.into_iter().enumerate() {
                let fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
                self.later(move |device| device.destroy_fence(fence, None));
                self.slots[at] = Slot { commands, fence, count: 0 };
            }

            let size = u64::from(WIDTH) * kernel.cell;
            let options = vk::BufferCreateInfo::default()
                .size(size)
                .usage(vk::BufferUsageFlags::STORAGE_BUFFER);
            let buffer = device.create_buffer(&options, None)?;
            self.later(move |device| device.destroy_buffer(buffer, None));
            let needs = device.get_buffer_memory_requirements(buffer);
            // Each total is touched once in a batch, so it can be where the
            // processor reads it.
            let visible =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let cached = visible | vk::MemoryPropertyFlags::HOST_CACHED;
            let find = |wanted: vk::MemoryPropertyFlags| {
                kinds.memory_types_as_slice().iter().enumerate().position(|(at, kind)| {
                    needs.memory_type_bits & (1 << at) != 0 && kind.property_flags.contains(wanted)
                })
            };
            let kind_of_memory =
                find(cached).or_else(|| find(visible)).ok_or("it has no memory for a buffer")?;
            let options = vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(kind_of_memory as u32);
            let memory = device.allocate_memory(&options, None)?;
            self.later(move |device| device.free_memory(memory, None));
            device.bind_buffer_memory(buffer, memory, 0)?;
            self.totals = device
                .map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())?
                .cast::<u8>();

            let bindings = [vk::DescriptorSetLayoutBinding::default()
                .descriptor_type(kind)
                .descriptor_count(1)
                .stage_flags(stage)];
            let options = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
            let sets = [device.create_descriptor_set_layout(&options, None)?];
            self.later(move |device| device.destroy_descriptor_set_layout(sets[0], None));
            let sizes = [vk::DescriptorPoolSize::default().ty(kind).descriptor_count(1)];
            let options = vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes);
            let pool = device.create_descriptor_pool(&options, None)?;
            self.later(move |device| device.destroy_descriptor_pool(pool, None));
            let options =
                vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&sets);
            self.set = device.allocate_descriptor_sets(&options)?[0];
            let whole = [vk::DescriptorBufferInfo::default().buffer(buffer).range(vk::WHOLE_SIZE)];
            let write = vk::WriteDescriptorSet::default()
                .dst_set(self.set)
                .descriptor_type(kind)
                .buffer_info(&whole);
            device.update_descriptor_sets(&[write], &[]);

            let told = [vk::PushConstantRange::default()
                .stage_flags(stage)
                .size(size_of::<Batch>() as u32)];
            let options = vk::PipelineLayoutCreateInfo::default()
                .set_layouts(&sets)
                .push_constant_ranges(&told);
            let layout = device.create_pipeline_layout(&options, None)?;
            self.layout = layout;
            self.later(move |device| device.destroy_pipeline_layout(layout, None));
            let options = vk::ShaderModuleCreateInfo::default().code(&words);
            let module = device.create_shader_module(&options, None)?;
            self.later(move |device| device.destroy_shader_module(module, None));
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(stage)
                .module(module)
                .name(c"sobras_main");
            let options = [vk::ComputePipelineCreateInfo::default().stage(stage).layout(layout)];
            let pipeline = device
                .create_compute_pipelines(vk::PipelineCache::null(), &options, None)
                .map_err(|(_, error)| error)?[0];
            self.pipeline = pipeline;
            self.later(move |device| device.destroy_pipeline(pipeline, None));
        }
        Ok(())
    }

    /// Sends a batch, without waiting for it.
    fn send(&mut self, at: usize, first: u64, count: u64, filled: u32) -> Result<()> {
        let width = u64::from(WIDTH);
        let batch = Batch {
            first,
            rounds: (count / width) as u32,
            rest: (count % width) as u32,
            filled,
            padding: 0,
        };
        let groups = (count.min(width) as u32).div_ceil(GROUP);
        let slot = self.slots[at];
        let (device, commands) = (&self.device, [slot.commands]);
        let once = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // What a batch leaves is for the next one, and at the end for the processor.
        let after = [vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::SHADER_WRITE)
            .dst_access_mask(
                vk::AccessFlags::SHADER_READ
                    | vk::AccessFlags::SHADER_WRITE
                    | vk::AccessFlags::HOST_READ,
            )];
        // SAFETY: the last commands of this slot ended, and all is of this device.
        unsafe {
            device.begin_command_buffer(slot.commands, &once)?;
            let point = vk::PipelineBindPoint::COMPUTE;
            device.cmd_bind_pipeline(slot.commands, point, self.pipeline);
            let sets = [self.set];
            device.cmd_bind_descriptor_sets(slot.commands, point, self.layout, 0, &sets, &[]);
            let told = std::slice::from_raw_parts((&raw const batch).cast(), size_of::<Batch>());
            let stage = vk::ShaderStageFlags::COMPUTE;
            device.cmd_push_constants(slot.commands, self.layout, stage, 0, told);
            device.cmd_dispatch(slot.commands, groups, 1, 1);
            let compute = vk::PipelineStageFlags::COMPUTE_SHADER;
            device.cmd_pipeline_barrier(
                slot.commands,
                compute,
                compute | vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &after,
                &[],
                &[],
            );
            device.end_command_buffer(slot.commands)?;
            device.reset_fences(&[slot.fence])?;
            let send = [vk::SubmitInfo::default().command_buffers(&commands)];
            device.queue_submit(self.queue, &send, slot.fence)?;
        }
        self.slots[at].count = count;
        Ok(())
    }

    /// Does batches until `next` gives no more: it is asked with how many
    /// numbers the card wants, and answers where to start and how many. Returns
    /// the totals, as they are in memory.
    pub fn run(&mut self, mut next: impl FnMut(u64, f64) -> Option<(u64, u64)>) -> Result<&[u8]> {
        let (mut filled, mut last) = (0u32, Instant::now());
        let (mut sent, mut done) = (0usize, 0usize);
        loop {
            while sent - done < 2
                && let Some((first, count)) = next(self.most, self.speed)
            {
                self.send(sent % 2, first, count, filled)?;
                filled = filled.max(count.min(WIDTH.into()) as u32);
                sent += 1;
            }
            if sent == done {
                break;
            }
            let slot = &mut self.slots[done % 2];
            let count = std::mem::take(&mut slot.count);
            // SAFETY: the fence is of this device, and was sent with the commands.
            unsafe { self.device.wait_for_fences(&[slot.fence], true, TIMEOUT.as_nanos() as u64)? };
            done += 1;
            let took = last.elapsed().as_secs_f64().max(1e-6);
            last = Instant::now();
            // The first one of a piece has nothing before it to hide what it costs.
            if done > 1 || self.speed == 0.0 {
                self.speed = count as f64 / took;
            }
            if count == self.most {
                self.most = (count as f64 * (BATCH / took).clamp(0.25, GROWTH)).max(1.0) as u64;
            }
        }
        // SAFETY: the memory is mapped, has these bytes, and the card ended.
        Ok(unsafe { std::slice::from_raw_parts(self.totals, filled as usize * self.cell as usize) })
    }
}

fn bytes_of(words: &[u32]) -> &[u8] {
    // SAFETY: any four bytes of a number are bytes.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), size_of_val(words)) }
}
