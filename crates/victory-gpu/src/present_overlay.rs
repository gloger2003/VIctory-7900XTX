//! Blend the Series S interface plane over the 1080p scene.
//! Adapted from sagouindupm's PresentX work in fxceless/victory-fork #188.

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::core::s;

const SHADER: &str = r#"
Texture2D<float4> overlay : register(t0);
SamplerState linearClamp : register(s0);
struct Vertex { float4 position : SV_Position; float2 uv : TEXCOORD0; };
Vertex vertex(uint id : SV_VertexID) {
    Vertex v;
    v.uv = float2((id << 1) & 2, id & 2);
    v.position = float4(v.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    return v;
}
float4 pixel(Vertex v) : SV_Target { return overlay.Sample(linearClamp, v.uv); }
"#;

pub(crate) struct Pass {
    root: ID3D12RootSignature,
    pipeline: ID3D12PipelineState,
    target: ID3D12DescriptorHeap,
    view: ID3D12DescriptorHeap,
}

// SAFETY: the COM objects are free-threaded, and the presenter serializes and waits for the list.
unsafe impl Send for Pass {}

impl Pass {
    pub(crate) fn new(device: &ID3D12Device, format: DXGI_FORMAT) -> windows::core::Result<Self> {
        let vertex = crate::host::compile(SHADER, s!("vertex"), s!("vs_5_1"))?;
        let pixel = crate::host::compile(SHADER, s!("pixel"), s!("ps_5_1"))?;
        let bytecode = |bytes: &[u8]| D3D12_SHADER_BYTECODE {
            pShaderBytecode: bytes.as_ptr().cast(),
            BytecodeLength: bytes.len(),
        };
        let range = D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: 1,
            ..Default::default()
        };
        let parameter = D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                    NumDescriptorRanges: 1,
                    pDescriptorRanges: &range,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        };
        let sampler = D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_LINEAR_MIP_POINT,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            MaxLOD: f32::MAX,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            ..Default::default()
        };
        // SAFETY: all descriptors and shader bytecode outlive the D3D12 creation calls.
        unsafe {
            let mut serialized = None;
            D3D12SerializeRootSignature(
                &D3D12_ROOT_SIGNATURE_DESC {
                    NumParameters: 1,
                    pParameters: &parameter,
                    NumStaticSamplers: 1,
                    pStaticSamplers: &sampler,
                    ..Default::default()
                },
                D3D_ROOT_SIGNATURE_VERSION_1,
                &mut serialized,
                None,
            )?;
            let serialized = serialized.ok_or_else(windows::core::Error::from_thread)?;
            let bytes = std::slice::from_raw_parts(serialized.GetBufferPointer().cast(), serialized.GetBufferSize());
            let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
            let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: bytecode(&vertex),
                PS: bytecode(&pixel),
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            desc.RTVFormats[0] = format;
            desc.BlendState.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D12_BLEND_ONE,
                DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D12_BLEND_OP_ADD,
                SrcBlendAlpha: D3D12_BLEND_ONE,
                DestBlendAlpha: D3D12_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D12_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
                ..Default::default()
            };
            let pipeline = device.CreateGraphicsPipelineState(&desc)?;
            let target = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                ..Default::default()
            })?;
            let view = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                ..Default::default()
            })?;
            Ok(Self { root, pipeline, target, view })
        }
    }

    pub(crate) fn draw(
        &self,
        device: &ID3D12Device,
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        plane: &ID3D12Resource,
        plane_format: DXGI_FORMAT,
        (width, height): (u32, u32),
    ) {
        // SAFETY: the source is readable, the back buffer is a target, and the caller waits before descriptor reuse.
        unsafe {
            let target = self.target.GetCPUDescriptorHandleForHeapStart();
            let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: plane_format,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() },
                },
            };
            device.CreateRenderTargetView(back, None, target);
            device.CreateShaderResourceView(plane, Some(&view), self.view.GetCPUDescriptorHandleForHeapStart());
            list.SetDescriptorHeaps(&[Some(self.view.clone())]);
            list.SetGraphicsRootSignature(&self.root);
            list.SetPipelineState(&self.pipeline);
            list.SetGraphicsRootDescriptorTable(0, self.view.GetGPUDescriptorHandleForHeapStart());
            list.OMSetRenderTargets(1, Some(&target), false, None);
            list.RSSetViewports(&[D3D12_VIEWPORT {
                Width: width as f32,
                Height: height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]);
            list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 }]);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.DrawInstanced(3, 1, 0, 0);
        }
    }
}

#[cfg(all(test, feature = "diagnostics"))]
#[test]
fn premultiplied_interface_blends_at_the_scene_resolution() {
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM as FORMAT;

    let host = crate::host::host().unwrap();
    let target = D3D12_RESOURCE_STATE_RENDER_TARGET;
    let texture = |size: u32| {
        let mut resource: Option<ID3D12Resource> = None;
        // SAFETY: the texture description is a valid single-sample RGBA8 render target.
        unsafe {
            host.device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: u64::from(size),
                    Height: size,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: FORMAT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                    ..Default::default()
                },
                target, None, &mut resource,
            ).unwrap();
        }
        resource.unwrap()
    };
    let (back, plane) = (texture(2), texture(4));
    let list = host.new_list().unwrap();
    let pass = Pass::new(&host.device, FORMAT).unwrap();
    let read = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
    let copy = D3D12_RESOURCE_STATE_COPY_SOURCE;
    host.output_views(|views| {
        let back_view = views.rtv(Some(&back), None);
        let plane_view = views.rtv(Some(&plane), None);
        // SAFETY: the list is open and both render targets are live and in their clear state.
        unsafe {
            list.list.ClearRenderTargetView(back_view, &[0.0, 0.0, 1.0, 1.0], None);
            list.list.ClearRenderTargetView(plane_view, &[0.5, 0.0, 0.0, 0.5], None);
        }
    });
    // SAFETY: the list is open and the barriers match the live textures' states.
    let (buffer, _) = unsafe {
        list.list.ResourceBarrier(&[crate::host::transition(&plane, target, read)]);
        pass.draw(&host.device, &list.list, &back, &plane, FORMAT, (2, 2));
        list.list.ResourceBarrier(&[crate::host::transition(&back, target, copy)]);
        crate::capture::read_back(&host.device, &list.list, &back).unwrap()
    };
    list.close();
    host.execute(&[&list]);
    // SAFETY: the GPU copy completed and the readback holds a two-pixel RGBA8 row.
    unsafe {
        let mut data = std::ptr::null_mut();
        buffer.Map(0, None, Some(&mut data)).unwrap();
        let row = std::slice::from_raw_parts(data.cast::<u8>(), 8);
        for pixel in row.chunks_exact(4) {
            assert!(pixel[0].abs_diff(128) <= 1 && pixel[2].abs_diff(127) <= 1, "{pixel:?}");
            assert_eq!((pixel[1], pixel[3]), (0, 255));
        }
        buffer.Unmap(0, None);
    }
}
