use super::{color_range, memory_type};
use crate::media::VideoFrame;
use anyhow::{ensure, Context, Result};
use ash::{vk, Device, Instance};
use std::os::fd::{FromRawFd, OwnedFd};

const NV12: vk::Format = vk::Format::G8_B8R8_2PLANE_420_UNORM;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct FormatKey {
    modifier: u64,
    matrix: u32,
    full_range: bool,
    chroma_cosited: bool,
}

impl From<&VideoFrame> for FormatKey {
    fn from(frame: &VideoFrame) -> Self {
        Self {
            modifier: frame.modifier,
            matrix: frame.matrix,
            full_range: frame.full_range,
            chroma_cosited: frame.chroma_cosited,
        }
    }
}

pub(super) struct VideoFormat {
    device: Device,
    pub key: FormatKey,
    pub conversion: vk::SamplerYcbcrConversion,
    pub sampler: vk::Sampler,
    pub descriptors: u32,
}

impl VideoFormat {
    pub fn new(
        instance: &Instance,
        device: &Device,
        physical: vk::PhysicalDevice,
        family: u32,
        frame: &VideoFrame,
    ) -> Result<Self> {
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut format_properties = vk::FormatProperties2::default().push_next(&mut list);
        unsafe {
            instance.get_physical_device_format_properties2(physical, NV12, &mut format_properties);
        }
        let mut modifiers = vec![
            vk::DrmFormatModifierPropertiesEXT::default();
            list.drm_format_modifier_count as usize
        ];
        list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut modifiers);
        let mut format_properties = vk::FormatProperties2::default().push_next(&mut list);
        unsafe {
            instance.get_physical_device_format_properties2(physical, NV12, &mut format_properties);
        }
        let selected = modifiers
            .iter()
            .find(|modifier| modifier.drm_format_modifier == frame.modifier)
            .with_context(|| {
                format!(
                    "NV12 modifier {:#018x} is not advertised by the runtime GPU",
                    frame.modifier
                )
            })?;
        ensure!(
            selected.drm_format_modifier_plane_count == 2,
            "NV12 modifier requires unsupported memory-plane count {}",
            selected.drm_format_modifier_plane_count
        );
        let mut required = vk::FormatFeatureFlags::SAMPLED_IMAGE
            | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR
            | vk::FormatFeatureFlags::SAMPLED_IMAGE_YCBCR_CONVERSION_LINEAR_FILTER
            | vk::FormatFeatureFlags::MIDPOINT_CHROMA_SAMPLES;
        if frame.chroma_cosited {
            required |= vk::FormatFeatureFlags::COSITED_CHROMA_SAMPLES;
        }
        ensure!(selected.drm_format_modifier_tiling_features.contains(required),
            "NV12 modifier {:#018x} lacks required linear/chroma sampling features: need {:?}, have {:?}",
            frame.modifier, required, selected.drm_format_modifier_tiling_features);
        let mut modifier = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(frame.modifier)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .queue_family_indices(std::slice::from_ref(&family));
        let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let input = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(NV12)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .push_next(&mut modifier)
            .push_next(&mut external);
        let mut ycbcr = vk::SamplerYcbcrConversionImageFormatProperties::default();
        let mut memory = vk::ExternalImageFormatProperties::default();
        let mut properties = vk::ImageFormatProperties2::default()
            .push_next(&mut ycbcr)
            .push_next(&mut memory);
        unsafe {
            instance.get_physical_device_image_format_properties2(physical, &input, &mut properties)
        }
        .with_context(|| format!("query NV12 DMA-BUF modifier {:#018x}", frame.modifier))?;
        ensure!(
            memory
                .external_memory_properties
                .external_memory_features
                .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE),
            "NV12 modifier {:#018x} is not DMA-BUF importable",
            frame.modifier
        );
        let mut format = Self {
            device: device.clone(),
            key: frame.into(),
            conversion: vk::SamplerYcbcrConversion::null(),
            sampler: vk::Sampler::null(),
            descriptors: ycbcr.combined_image_sampler_descriptor_count,
        };
        let model = match frame.matrix {
            0 => vk::SamplerYcbcrModelConversion::YCBCR_601,
            1 => vk::SamplerYcbcrModelConversion::YCBCR_709,
            2 => vk::SamplerYcbcrModelConversion::YCBCR_2020,
            _ => unreachable!("native boundary accepts only the three SDR matrices"),
        };
        let range = if frame.full_range {
            vk::SamplerYcbcrRange::ITU_FULL
        } else {
            vk::SamplerYcbcrRange::ITU_NARROW
        };
        let x = if frame.chroma_cosited {
            vk::ChromaLocation::COSITED_EVEN
        } else {
            vk::ChromaLocation::MIDPOINT
        };
        unsafe {
            format.conversion = device
                .create_sampler_ycbcr_conversion(
                    &vk::SamplerYcbcrConversionCreateInfo::default()
                        .format(NV12)
                        .ycbcr_model(model)
                        .ycbcr_range(range)
                        .x_chroma_offset(x)
                        .y_chroma_offset(vk::ChromaLocation::MIDPOINT)
                        .chroma_filter(vk::Filter::LINEAR),
                    None,
                )
                .context("create NV12 YCbCr conversion")?;
            let mut conversion =
                vk::SamplerYcbcrConversionInfo::default().conversion(format.conversion);
            format.sampler = device
                .create_sampler(
                    &vk::SamplerCreateInfo::default()
                        .push_next(&mut conversion)
                        .min_filter(vk::Filter::LINEAR)
                        .mag_filter(vk::Filter::LINEAR)
                        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                    None,
                )
                .context("create immutable NV12 conversion sampler")?;
        }
        Ok(format)
    }
}

impl Drop for VideoFormat {
    fn drop(&mut self) {
        unsafe {
            self.device.destroy_sampler(self.sampler, None);
            self.device
                .destroy_sampler_ycbcr_conversion(self.conversion, None);
        }
    }
}

pub(super) struct ImportedVideo {
    device: Device,
    image: vk::Image,
    memory: vk::DeviceMemory,
    pub view: vk::ImageView,
    pub transfer: u32,
    pub primaries: u32,
}

impl ImportedVideo {
    pub fn new(
        instance: &Instance,
        device: &Device,
        memory: &vk::PhysicalDeviceMemoryProperties,
        format: &VideoFormat,
        frame: &VideoFrame,
    ) -> Result<Self> {
        // The negotiated V4L2 exporter uses a single allocation with two NV12
        // plane layouts. Distinct allocations need DISJOINT image support and
        // a separate negotiated import contract; never repack them on the CPU.
        ensure!(frame.planes[0].fd == frame.planes[1].fd,
            "NV12 export uses distinct plane allocations; non-disjoint DMA-BUF import requires one allocation");
        let mut image = Self {
            device: device.clone(),
            image: vk::Image::null(),
            memory: vk::DeviceMemory::null(),
            view: vk::ImageView::null(),
            transfer: frame.transfer,
            primaries: frame.primaries,
        };
        let planes = frame.planes.map(|plane| {
            vk::SubresourceLayout::default()
                .offset(plane.offset)
                .row_pitch(u64::from(plane.stride))
        });
        let mut modifier = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(frame.modifier)
            .plane_layouts(&planes);
        let mut external = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        unsafe {
            image.image = device
                .create_image(
                    &vk::ImageCreateInfo::default()
                        .push_next(&mut modifier)
                        .push_next(&mut external)
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(NV12)
                        .extent(vk::Extent3D {
                            width: frame.width,
                            height: frame.height,
                            depth: 1,
                        })
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                        .usage(vk::ImageUsageFlags::SAMPLED)
                        .sharing_mode(vk::SharingMode::EXCLUSIVE),
                    None,
                )
                .context("create image with decoder NV12 DRM plane layouts")?;
            let requirements = device.get_image_memory_requirements(image.image);
            let fd = libc::fcntl(frame.planes[0].fd, libc::F_DUPFD_CLOEXEC, 0);
            if fd < 0 {
                return Err(std::io::Error::last_os_error()).context("duplicate V4L2 DMA-BUF fd");
            }
            let fd = OwnedFd::from_raw_fd(fd);
            let mut properties = vk::MemoryFdPropertiesKHR::default();
            let external_fd = ash::khr::external_memory_fd::Device::new(instance, device);
            use std::os::fd::AsRawFd;
            external_fd
                .get_memory_fd_properties(
                    vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                    fd.as_raw_fd(),
                    &mut properties,
                )
                .context("query V4L2 DMA-BUF memory type")?;
            let (index, _) = memory_type(
                memory,
                requirements.memory_type_bits & properties.memory_type_bits,
                vk::MemoryPropertyFlags::empty(),
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )?;
            let mut import = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
                .fd(fd.as_raw_fd());
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image.image);
            image.memory = device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(requirements.size)
                        .memory_type_index(index)
                        .push_next(&mut import)
                        .push_next(&mut dedicated),
                    None,
                )
                .context("import V4L2 NV12 DMA-BUF allocation")?;
            // Vulkan takes fd ownership only on successful allocation.
            std::mem::forget(fd);
            device
                .bind_image_memory(image.image, image.memory, 0)
                .context("bind NV12 DMA-BUF memory")?;
            let mut conversion =
                vk::SamplerYcbcrConversionInfo::default().conversion(format.conversion);
            image.view = device
                .create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .push_next(&mut conversion)
                        .image(image.image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(NV12)
                        .subresource_range(color_range(0)),
                    None,
                )
                .context("create NV12 YCbCr image view")?;
        }
        Ok(image)
    }

    pub fn acquire(&self, cmd: vk::CommandBuffer, family: u32) {
        self.barrier(
            cmd,
            vk::QUEUE_FAMILY_FOREIGN_EXT,
            family,
            vk::ImageLayout::GENERAL,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::AccessFlags::empty(),
            vk::AccessFlags::SHADER_READ,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
        );
    }

    pub fn release(&self, cmd: vk::CommandBuffer, family: u32) {
        self.barrier(
            cmd,
            family,
            vk::QUEUE_FAMILY_FOREIGN_EXT,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::ImageLayout::GENERAL,
            vk::AccessFlags::SHADER_READ,
            vk::AccessFlags::empty(),
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn barrier(
        &self,
        cmd: vk::CommandBuffer,
        src: u32,
        dst: u32,
        old: vk::ImageLayout,
        new: vk::ImageLayout,
        read: vk::AccessFlags,
        write: vk::AccessFlags,
        before: vk::PipelineStageFlags,
        after: vk::PipelineStageFlags,
    ) {
        unsafe {
            self.device.cmd_pipeline_barrier(
                cmd,
                before,
                after,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[vk::ImageMemoryBarrier::default()
                    .image(self.image)
                    .subresource_range(color_range(0))
                    .src_queue_family_index(src)
                    .dst_queue_family_index(dst)
                    .old_layout(old)
                    .new_layout(new)
                    .src_access_mask(read)
                    .dst_access_mask(write)],
            );
        }
    }
}

impl Drop for ImportedVideo {
    fn drop(&mut self) {
        unsafe {
            self.device.destroy_image_view(self.view, None);
            self.device.destroy_image(self.image, None);
            self.device.free_memory(self.memory, None);
        }
    }
}

#[cfg(test)]
mod tests {
    #[repr(C)]
    struct PrimariesInfo {
        primaries: i32,
        white: [f64; 2],
        red: [f64; 2],
        green: [f64; 2],
        blue: [f64; 2],
    }
    unsafe extern "C" {
        fn gst_video_color_primaries_get_info(primaries: i32) -> *const PrimariesInfo;
    }

    fn solve(mut matrix: [[f64; 3]; 3], mut value: [f64; 3]) -> [f64; 3] {
        for col in 0..3 {
            let pivot = (col..3)
                .max_by(|&a, &b| matrix[a][col].abs().total_cmp(&matrix[b][col].abs()))
                .unwrap();
            matrix.swap(col, pivot);
            value.swap(col, pivot);
            let divisor = matrix[col][col];
            for x in col..3 {
                matrix[col][x] /= divisor;
            }
            value[col] /= divisor;
            for row in 0..3 {
                if row == col {
                    continue;
                }
                let scale = matrix[row][col];
                for x in col..3 {
                    matrix[row][x] -= scale * matrix[col][x];
                }
                value[row] -= scale * value[col];
            }
        }
        value
    }

    fn rgb_to_xyz(info: &PrimariesInfo) -> [[f64; 3]; 3] {
        let columns =
            [info.red, info.green, info.blue].map(|[x, y]| [x / y, 1.0, (1.0 - x - y) / y]);
        let raw = std::array::from_fn(|row| std::array::from_fn(|col| columns[col][row]));
        let [x, y] = info.white;
        let scale = solve(raw, [x / y, 1.0, (1.0 - x - y) / y]);
        std::array::from_fn(|row| std::array::from_fn(|col| raw[row][col] * scale[col]))
    }

    #[test]
    fn shader_smpte170m_to_bt709_preserves_xyz_and_neutral_axis() {
        // Read the real linked GStreamer primaries table, then independently
        // derive the shader's matrix. No duplicated xy table or RGB fixture.
        let source = unsafe { &*gst_video_color_primaries_get_info(4) };
        let target = unsafe { &*gst_video_color_primaries_get_info(1) };
        assert_eq!(source.white, target.white);
        let source = rgb_to_xyz(source);
        let target = rgb_to_xyz(target);
        let shader = include_str!("../../shaders/cinema.frag");
        let values: Vec<f64> = shader
            .split("const mat3 SMPTE170M_TO_BT709 = mat3(")
            .nth(1)
            .unwrap()
            .split(");")
            .next()
            .unwrap()
            .split(',')
            .map(|v| v.trim().parse().unwrap())
            .collect();
        assert_eq!(values.len(), 9);
        for col in 0..3 {
            let expected = solve(target, std::array::from_fn(|row| source[row][col]));
            for row in 0..3 {
                assert!(
                    (values[col * 3 + row] - expected[row]).abs() < 1e-6,
                    "shader coefficient [{row},{col}] does not preserve source XYZ"
                );
            }
        }
        for row in 0..3 {
            let white: f64 = (0..3).map(|col| values[col * 3 + row]).sum();
            assert!(
                (white - 1.0).abs() < 1e-6,
                "shader changes the D65 neutral axis"
            );
        }
        assert_eq!(std::mem::size_of::<super::super::Constants>(), 96);
    }
}
