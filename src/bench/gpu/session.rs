use std::io::Cursor;
use std::time::{Duration, Instant};

use ash::{Device, Instance, vk};

use crate::Result;

const MEASURE: Duration = Duration::from_secs(2);
/// Long enough to hide the cost of sending it, and short enough for Windows,
/// which resets a card that does not answer for two seconds.
const SUBMISSION: Duration = Duration::from_millis(50);
const TIMEOUT: Duration = Duration::from_secs(20);
const RESULTS: u64 = 1024 * 16;

type Cleanup = Box<dyn FnOnce(&Device)>;

/// One open card. What it creates is destroyed with it, last made first.
pub struct Session {
    device: Device,
    queue: vk::Queue,
    commands: vk::CommandBuffer,
    fence: vk::Fence,
    memory: vk::PhysicalDeviceMemoryProperties,
    cleanup: Vec<Cleanup>,
}

pub struct Kernel {
    pipeline: vk::Pipeline,
    layout: vk::PipelineLayout,
    set: vk::DescriptorSet,
}

impl Drop for Session {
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

impl Session {
    pub fn open(
        instance: &Instance,
        card: vk::PhysicalDevice,
        memory: vk::PhysicalDeviceMemoryProperties,
    ) -> Result<Self> {
        // SAFETY: the card comes from the instance, and the options outlive the calls.
        unsafe {
            let family = instance
                .get_physical_device_queue_family_properties(card)
                .iter()
                .position(|family| family.queue_flags.contains(vk::QueueFlags::COMPUTE))
                .ok_or("it cannot compute")? as u32;
            let queues = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(family)
                .queue_priorities(&[1.0])];
            let options = vk::DeviceCreateInfo::default().queue_create_infos(&queues);
            let device = instance.create_device(card, &options, None)?;
            let mut session = Self {
                queue: device.get_device_queue(family, 0),
                device,
                commands: vk::CommandBuffer::null(),
                fence: vk::Fence::null(),
                memory,
                cleanup: Vec::new(),
            };
            let device = session.device.clone();
            let pool = device.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            session.later(move |device| device.destroy_command_pool(pool, None));
            let fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
            session.later(move |device| device.destroy_fence(fence, None));
            session.fence = fence;
            session.commands = device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .command_buffer_count(1),
            )?[0];
            Ok(session)
        }
    }

    fn later(&mut self, destroy: impl FnOnce(&Device) + 'static) {
        self.cleanup.push(Box::new(destroy));
    }

    /// A buffer in the memory of the card, filled so that it is really there.
    fn buffer(&mut self, size: u64) -> Result<vk::Buffer> {
        let device = self.device.clone();
        let usage = vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST;
        // SAFETY: the device is alive, and the memory fits what the buffer asks for.
        let buffer = unsafe {
            let options = vk::BufferCreateInfo::default().size(size).usage(usage);
            let buffer = device.create_buffer(&options, None)?;
            self.later(move |device| device.destroy_buffer(buffer, None));
            let needs = device.get_buffer_memory_requirements(buffer);
            let local = vk::MemoryPropertyFlags::DEVICE_LOCAL;
            let kind = (0..self.memory.memory_type_count)
                .find(|&index| {
                    needs.memory_type_bits & (1 << index) != 0
                        && self.memory.memory_types[index as usize].property_flags.contains(local)
                })
                .ok_or("it has no memory for a buffer")?;
            let options = vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(kind);
            let memory = device.allocate_memory(&options, None)?;
            self.later(move |device| device.free_memory(memory, None));
            device.bind_buffer_memory(buffer, memory, 0)?;
            buffer
        };
        self.submit(|device, commands| {
            // SAFETY: the commands are being recorded, and the buffer is bound.
            unsafe { device.cmd_fill_buffer(commands, buffer, 0, vk::WHOLE_SIZE, 0x5EED_5EED) }
        })?;
        Ok(buffer)
    }

    /// Prepares a shader that writes in one buffer and may read from another.
    pub fn kernel(&mut self, code: &[u8], input: Option<u64>) -> Result<Kernel> {
        let mut buffers = vec![self.buffer(RESULTS)?];
        if let Some(size) = input {
            buffers.push(self.buffer(size)?);
        }
        let kind = vk::DescriptorType::STORAGE_BUFFER;
        let bindings: Vec<_> = (0..buffers.len() as u32)
            .map(|binding| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(binding)
                    .descriptor_type(kind)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE)
            })
            .collect();
        let words = ash::util::read_spv(&mut Cursor::new(code))?;
        let device = self.device.clone();
        // SAFETY: the device is alive, the options outlive the calls, and naga
        // validated the shader, whose bindings are these buffers in order.
        unsafe {
            let options = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
            let sets = [device.create_descriptor_set_layout(&options, None)?];
            self.later(move |device| device.destroy_descriptor_set_layout(sets[0], None));

            let sizes =
                [vk::DescriptorPoolSize::default().ty(kind).descriptor_count(buffers.len() as u32)];
            let options = vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes);
            let pool = device.create_descriptor_pool(&options, None)?;
            self.later(move |device| device.destroy_descriptor_pool(pool, None));
            let options =
                vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&sets);
            let set = device.allocate_descriptor_sets(&options)?[0];
            for (binding, &buffer) in buffers.iter().enumerate() {
                let whole =
                    [vk::DescriptorBufferInfo::default().buffer(buffer).range(vk::WHOLE_SIZE)];
                let write = vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(binding as u32)
                    .descriptor_type(kind)
                    .buffer_info(&whole);
                device.update_descriptor_sets(&[write], &[]);
            }

            let options = vk::PipelineLayoutCreateInfo::default().set_layouts(&sets);
            let layout = device.create_pipeline_layout(&options, None)?;
            self.later(move |device| device.destroy_pipeline_layout(layout, None));
            let options = vk::ShaderModuleCreateInfo::default().code(&words);
            let module = device.create_shader_module(&options, None)?;
            self.later(move |device| device.destroy_shader_module(module, None));
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(module)
                .name(c"main");
            let options = [vk::ComputePipelineCreateInfo::default().stage(stage).layout(layout)];
            let pipeline = device
                .create_compute_pipelines(vk::PipelineCache::null(), &options, None)
                .map_err(|(_, error)| error)?[0];
            self.later(move |device| device.destroy_pipeline(pipeline, None));
            Ok(Kernel { pipeline, layout, set })
        }
    }

    /// Records, sends and waits. Returns how long the card took.
    fn submit(&self, record: impl FnOnce(&Device, vk::CommandBuffer)) -> Result<Duration> {
        let commands = [self.commands];
        let once = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: the last submission ended, so the commands and the fence are free.
        unsafe {
            self.device.begin_command_buffer(self.commands, &once)?;
            record(&self.device, self.commands);
            self.device.end_command_buffer(self.commands)?;
            self.device.reset_fences(&[self.fence])?;
            let batch = [vk::SubmitInfo::default().command_buffers(&commands)];
            let start = Instant::now();
            self.device.queue_submit(self.queue, &batch, self.fence)?;
            self.device.wait_for_fences(&[self.fence], true, TIMEOUT.as_nanos() as u64)?;
            Ok(start.elapsed())
        }
    }

    /// The best units per second of a kernel. An idle card starts slow, and
    /// needs a while of work to raise its clocks.
    pub fn rate(&self, kernel: &Kernel, groups: u32, units_per_group: f64) -> Result<f64> {
        let start = Instant::now();
        let mut repeats = 1u32;
        let mut best = 0.0f64;
        while start.elapsed() < MEASURE {
            let took = self.submit(|device, commands| {
                let point = vk::PipelineBindPoint::COMPUTE;
                // SAFETY: the commands are being recorded, and the kernel is of this session.
                unsafe {
                    device.cmd_bind_pipeline(commands, point, kernel.pipeline);
                    let sets = [kernel.set];
                    device.cmd_bind_descriptor_sets(commands, point, kernel.layout, 0, &sets, &[]);
                    for _ in 0..repeats {
                        device.cmd_dispatch(commands, groups, 1, 1);
                    }
                }
            })?;
            let units = f64::from(repeats) * f64::from(groups) * units_per_group;
            best = best.max(units / took.as_secs_f64());
            if took < SUBMISSION {
                repeats *= 2;
            }
        }
        Ok(best)
    }
}
