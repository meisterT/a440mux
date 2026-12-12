//! Unified instanced wgpu renderer for anti-aliased SDF rounded UI chrome and shared-atlas text.

use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use wgpu::util::DeviceExt;
use winit::window::Window;

use crate::atlas::{ATLAS_SIZE, GlyphAtlas};
use crate::layout::Rect;

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct GlobalsUniform {
    screen_size: [f32; 2],
    _pad: [f32; 2],
}

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
pub struct QuadInstance {
    pub pos: [f32; 2],
    pub size: [f32; 2],
    pub uv_pos: [f32; 2],
    pub uv_size: [f32; 2],
    pub color: [f32; 4],
    pub mode: u32,
    pub radius: f32,
    pub border_w: f32,
    /// Powerline shape id for `mode == 3` (see `box_draw::powerline_shape`); 0 otherwise.
    pub shape: u32,
}

pub struct DrawList {
    pub instances: Vec<QuadInstance>,
}

impl DrawList {
    pub fn new() -> Self {
        Self {
            instances: Vec::with_capacity(16_384),
        }
    }

    pub fn clear(&mut self) {
        self.instances.clear();
    }

    pub fn rect(&mut self, r: Rect, color: [f32; 4]) {
        self.rounded_rect(r, 0.0, color);
    }

    pub fn rounded_rect(&mut self, r: Rect, radius: f32, color: [f32; 4]) {
        if r.w <= 0.0 || r.h <= 0.0 {
            return;
        }
        self.instances.push(QuadInstance {
            pos: [r.x, r.y],
            size: [r.w, r.h],
            uv_pos: [0.0, 0.0],
            uv_size: [0.0, 0.0],
            color,
            mode: 0,
            radius,
            border_w: 0.0,
            shape: 0,
        });
    }

    pub fn circle(&mut self, cx: f32, cy: f32, diameter: f32, color: [f32; 4]) {
        let half = diameter * 0.5;
        self.rounded_rect(
            Rect {
                x: cx - half,
                y: cy - half,
                w: diameter,
                h: diameter,
            },
            half,
            color,
        );
    }

    pub fn border(&mut self, r: Rect, thickness: f32, color: [f32; 4]) {
        self.rounded_border(r, 0.0, thickness, color);
    }

    pub fn rounded_border(&mut self, r: Rect, radius: f32, thickness: f32, color: [f32; 4]) {
        if r.w <= 0.0 || r.h <= 0.0 {
            return;
        }
        self.instances.push(QuadInstance {
            pos: [r.x, r.y],
            size: [r.w, r.h],
            uv_pos: [0.0, 0.0],
            uv_size: [0.0, 0.0],
            color,
            mode: 2,
            radius,
            border_w: thickness,
            shape: 0,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn text(
        &mut self,
        atlas: &mut GlyphAtlas,
        x: f32,
        y: f32,
        max_x: f32,
        s: &str,
        color: [f32; 4],
        bold: bool,
        font_size: f32,
    ) {
        let mut pen_x = x;
        let advance = (font_size * 0.6).ceil();
        for ch in s.chars() {
            if pen_x + advance > max_x {
                break;
            }
            if let Some(g) = atlas.get_or_rasterize(ch, bold, false, font_size) {
                self.instances.push(QuadInstance {
                    pos: [pen_x + g.offset_x, y + g.offset_y],
                    size: [g.width, g.height],
                    uv_pos: g.uv_pos,
                    uv_size: g.uv_size,
                    color,
                    mode: 1,
                    radius: 0.0,
                    border_w: 0.0,
                    shape: 0,
                });
            }
            pen_x += advance;
        }
    }

    /// Draw proportional sans-serif UI text with real glyph advances, stopping at `max_x`.
    #[allow(clippy::too_many_arguments)]
    pub fn ui_text(
        &mut self,
        atlas: &mut GlyphAtlas,
        x: f32,
        y: f32,
        max_x: f32,
        s: &str,
        color: [f32; 4],
        bold: bool,
        font_size: f32,
    ) {
        let mut pen_x = x;
        for ch in s.chars() {
            let adv = atlas.char_advance(ch, bold, true, font_size);
            if pen_x + adv > max_x + 0.5 {
                break;
            }
            if let Some(g) = atlas.get_or_rasterize_styled(ch, bold, false, true, font_size) {
                self.instances.push(QuadInstance {
                    pos: [pen_x + g.offset_x, y + g.offset_y],
                    size: [g.width, g.height],
                    uv_pos: g.uv_pos,
                    uv_size: g.uv_size,
                    color,
                    mode: 1,
                    radius: 0.0,
                    border_w: 0.0,
                    shape: 0,
                });
            }
            pen_x += adv;
        }
    }

    /// Draw proportional sans-serif UI text clipped cleanly with `…` if it exceeds `max_x`.
    #[allow(clippy::too_many_arguments)]
    pub fn ui_text_ellipsis(
        &mut self,
        atlas: &mut GlyphAtlas,
        x: f32,
        y: f32,
        max_x: f32,
        s: &str,
        color: [f32; 4],
        bold: bool,
        font_size: f32,
    ) {
        let avail = (max_x - x).max(0.0);
        if avail <= 1.0 {
            return;
        }
        if atlas.measure_text(s, bold, true, font_size) <= avail + 0.5 {
            self.ui_text(atlas, x, y, max_x, s, color, bold, font_size);
            return;
        }
        let ell_w = atlas.char_advance('…', bold, true, font_size);
        let budget = (avail - ell_w).max(0.0);
        let mut acc = 0.0f32;
        let mut out = String::new();
        for ch in s.chars() {
            let w = atlas.char_advance(ch, bold, true, font_size);
            if acc + w > budget {
                break;
            }
            out.push(ch);
            acc += w;
        }
        out.push('…');
        self.ui_text(atlas, x, y, max_x, &out, color, bold, font_size);
    }

    /// Exact horizontal pixel width rendered by `DrawList::text` (monospace) for `s` at `font_size`.
    pub fn measure_text(s: &str, font_size: f32) -> f32 {
        let advance = (font_size * 0.6).ceil().max(1.0);
        s.chars().count() as f32 * advance
    }

    /// Draw single-line text clipped cleanly with a trailing `…` ellipsis if it exceeds `max_x`.
    #[allow(clippy::too_many_arguments)]
    pub fn text_ellipsis(
        &mut self,
        atlas: &mut GlyphAtlas,
        x: f32,
        y: f32,
        max_x: f32,
        s: &str,
        color: [f32; 4],
        bold: bool,
        font_size: f32,
    ) {
        let advance = (font_size * 0.6).ceil().max(1.0);
        let max_chars = ((max_x - x).max(0.0) / advance).floor() as usize;
        if max_chars == 0 {
            return;
        }
        let count = s.chars().count();
        if count <= max_chars {
            self.text(atlas, x, y, max_x, s, color, bold, font_size);
        } else if max_chars == 1 {
            self.text(atlas, x, y, max_x, "…", color, bold, font_size);
        } else {
            let mut truncated: String = s.chars().take(max_chars - 1).collect();
            truncated.push('…');
            self.text(atlas, x, y, max_x, &truncated, color, bold, font_size);
        }
    }

    /// Draw a fitted Nerd Font icon spanning `cells` cells starting at `cell_x`.
    #[allow(clippy::too_many_arguments)]
    pub fn icon_at(
        &mut self,
        atlas: &mut GlyphAtlas,
        cell_x: f32,
        cell_y: f32,
        ch: char,
        cells: u8,
        color: [f32; 4],
        font_size: f32,
    ) {
        if let Some(g) = atlas.get_or_rasterize_icon(ch, font_size, cells) {
            self.instances.push(QuadInstance {
                pos: [cell_x + g.offset_x, cell_y + g.offset_y],
                size: [g.width, g.height],
                uv_pos: g.uv_pos,
                uv_size: g.uv_size,
                color,
                mode: 1,
                radius: 0.0,
                border_w: 0.0,
                shape: 0,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn glyph_at(
        &mut self,
        atlas: &mut GlyphAtlas,
        cell_x: f32,
        cell_y: f32,
        cell_w: f32,
        cell_h: f32,
        wide: bool,
        ch: char,
        color: [f32; 4],
        bold: bool,
        italic: bool,
        font_size: f32,
    ) {
        let span_w = if wide { cell_w * 2.0 } else { cell_w };
        if crate::box_draw::draw_powerline(self, cell_x, cell_y, span_w, cell_h, ch, color) {
            return;
        }
        if crate::box_draw::draw_box_or_block(self, cell_x, cell_y, span_w, cell_h, ch, color) {
            return;
        }
        if let Some(g) = atlas.get_or_rasterize(ch, bold, italic, font_size) {
            let extra_x = if wide && g.width < span_w {
                ((span_w - g.width) * 0.5 - g.offset_x).max(0.0)
            } else {
                0.0
            };
            self.instances.push(QuadInstance {
                pos: [cell_x + g.offset_x + extra_x, cell_y + g.offset_y],
                size: [g.width, g.height],
                uv_pos: g.uv_pos,
                uv_size: g.uv_size,
                color,
                mode: 1,
                radius: 0.0,
                border_w: 0.0,
                shape: 0,
            });
        }
    }
}

impl Default for DrawList {
    fn default() -> Self {
        Self::new()
    }
}

pub struct GpuRenderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    globals_buf: wgpu::Buffer,
    globals_bg: wgpu::BindGroup,
    atlas_tex: wgpu::Texture,
    atlas_bg: wgpu::BindGroup,
    instance_buf: wgpu::Buffer,
    instance_cap: usize,
    scale_factor: f32,
}

impl GpuRenderer {
    pub fn new(window: Arc<Window>) -> anyhow::Result<Self> {
        let size = window.inner_size();
        let scale_factor = (window.scale_factor() as f32).clamp(1.0, 4.0);
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            ..Default::default()
        });
        let surface = instance.create_surface(window)?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .ok_or_else(|| anyhow::anyhow!("no suitable GPU adapter found"))?;

        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("a440mux-device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                memory_hints: wgpu::MemoryHints::Performance,
            },
            None,
        ))?;

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| f.is_srgb())
            .unwrap_or(caps.formats[0]);

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &config);

        let globals = GlobalsUniform {
            screen_size: [
                config.width as f32 / scale_factor,
                config.height as f32 / scale_factor,
            ],
            _pad: [0.0, 0.0],
        };
        let globals_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("globals-buf"),
            contents: bytemuck::bytes_of(&globals),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let globals_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("globals-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let globals_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("globals-bg"),
            layout: &globals_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: globals_buf.as_entire_binding(),
            }],
        });

        let atlas_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("glyph-atlas"),
            size: wgpu::Extent3d {
                width: ATLAS_SIZE,
                height: ATLAS_SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let atlas_view = atlas_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let atlas_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });

        let atlas_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("atlas-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        multisampled: false,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let atlas_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("atlas-bg"),
            layout: &atlas_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&atlas_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&atlas_sampler),
                },
            ],
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("quad-shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("quad-pipeline-layout"),
            bind_group_layouts: &[&globals_bgl, &atlas_bgl],
            push_constant_ranges: &[],
        });

        let instance_layout = wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<QuadInstance>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &[
                wgpu::VertexAttribute {
                    offset: 0,
                    shader_location: 0,
                    format: wgpu::VertexFormat::Float32x2,
                },
                wgpu::VertexAttribute {
                    offset: 8,
                    shader_location: 1,
                    format: wgpu::VertexFormat::Float32x2,
                },
                wgpu::VertexAttribute {
                    offset: 16,
                    shader_location: 2,
                    format: wgpu::VertexFormat::Float32x2,
                },
                wgpu::VertexAttribute {
                    offset: 24,
                    shader_location: 3,
                    format: wgpu::VertexFormat::Float32x2,
                },
                wgpu::VertexAttribute {
                    offset: 32,
                    shader_location: 4,
                    format: wgpu::VertexFormat::Float32x4,
                },
                wgpu::VertexAttribute {
                    offset: 48,
                    shader_location: 5,
                    format: wgpu::VertexFormat::Uint32,
                },
                wgpu::VertexAttribute {
                    offset: 52,
                    shader_location: 6,
                    format: wgpu::VertexFormat::Float32,
                },
                wgpu::VertexAttribute {
                    offset: 56,
                    shader_location: 7,
                    format: wgpu::VertexFormat::Float32,
                },
                wgpu::VertexAttribute {
                    offset: 60,
                    shader_location: 8,
                    format: wgpu::VertexFormat::Uint32,
                },
            ],
        };

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("quad-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[instance_layout],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let instance_cap = 32_768;
        let instance_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("instance-buf"),
            size: (instance_cap * std::mem::size_of::<QuadInstance>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Ok(Self {
            surface,
            device,
            queue,
            config,
            pipeline,
            globals_buf,
            globals_bg,
            atlas_tex,
            atlas_bg,
            instance_buf,
            instance_cap,
            scale_factor,
        })
    }

    pub fn set_scale_factor(&mut self, scale_factor: f32) {
        self.scale_factor = scale_factor.clamp(1.0, 4.0);
        let globals = GlobalsUniform {
            screen_size: [
                self.config.width as f32 / self.scale_factor,
                self.config.height as f32 / self.scale_factor,
            ],
            _pad: [0.0, 0.0],
        };
        self.queue
            .write_buffer(&self.globals_buf, 0, bytemuck::bytes_of(&globals));
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
        let globals = GlobalsUniform {
            screen_size: [
                width as f32 / self.scale_factor,
                height as f32 / self.scale_factor,
            ],
            _pad: [0.0, 0.0],
        };
        self.queue
            .write_buffer(&self.globals_buf, 0, bytemuck::bytes_of(&globals));
    }

    pub fn size(&self) -> (f32, f32) {
        (
            self.config.width as f32 / self.scale_factor,
            self.config.height as f32 / self.scale_factor,
        )
    }

    pub fn render(
        &mut self,
        atlas: &mut GlyphAtlas,
        draw_list: &DrawList,
        clear_rgba: [f64; 4],
    ) -> Result<(), wgpu::SurfaceError> {
        if atlas.dirty {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.atlas_tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                atlas.pixels(),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(ATLAS_SIZE),
                    rows_per_image: Some(ATLAS_SIZE),
                },
                wgpu::Extent3d {
                    width: ATLAS_SIZE,
                    height: ATLAS_SIZE,
                    depth_or_array_layers: 1,
                },
            );
            atlas.dirty = false;
        }

        if draw_list.instances.len() > self.instance_cap {
            self.instance_cap = draw_list.instances.len().next_power_of_two();
            self.instance_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("instance-buf"),
                size: (self.instance_cap * std::mem::size_of::<QuadInstance>()) as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
        }

        if !draw_list.instances.is_empty() {
            self.queue.write_buffer(
                &self.instance_buf,
                0,
                bytemuck::cast_slice(&draw_list.instances),
            );
        }

        let output = self.surface.get_current_texture()?;
        let view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("render-encoder"),
            });

        {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("main-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: clear_rgba[0],
                            g: clear_rgba[1],
                            b: clear_rgba[2],
                            a: clear_rgba[3],
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });

            if !draw_list.instances.is_empty() {
                rpass.set_pipeline(&self.pipeline);
                rpass.set_bind_group(0, &self.globals_bg, &[]);
                rpass.set_bind_group(1, &self.atlas_bg, &[]);
                rpass.set_vertex_buffer(0, self.instance_buf.slice(..));
                rpass.draw(0..6, 0..draw_list.instances.len() as u32);
            }
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        output.present();
        Ok(())
    }
}
