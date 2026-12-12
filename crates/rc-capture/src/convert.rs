//! BGRA to NV12 conversion on the GPU, with letterboxing and optional timing.

use std::time::Duration;

use windows::Win32::Graphics::Direct3D::Fxc::{
    D3DCOMPILE_ENABLE_STRICTNESS, D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCOMPILE_WARNINGS_ARE_ERRORS,
    D3DCompile,
};
use windows::Win32::Graphics::Direct3D::{D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_ASYNC_GETDATA_DONOTFLUSH, D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC,
    D3D11_COMPARISON_NEVER, D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, D3D11_QUERY,
    D3D11_QUERY_DATA_TIMESTAMP_DISJOINT, D3D11_QUERY_DESC, D3D11_QUERY_EVENT,
    D3D11_QUERY_TIMESTAMP, D3D11_QUERY_TIMESTAMP_DISJOINT, D3D11_SAMPLER_DESC,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, ID3D11Buffer, ID3D11Device,
    ID3D11DeviceContext, ID3D11PixelShader, ID3D11Query, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11VertexShader,
};
use windows::core::{BOOL, PCSTR, s};

use crate::capture::GpuTiming;
use crate::device::GraphicsDevice;
use crate::pool::PoolSlot;
use crate::{Context, Error, missing};

const SHADER_SOURCE: &str = include_str!("nv12.hlsl");

/// Black in BT.709 limited range.
const BLACK_LUMA: [f32; 4] = [16.0 / 255.0, 0.0, 0.0, 0.0];
const BLACK_CHROMA: [f32; 4] = [128.0 / 255.0, 128.0 / 255.0, 0.0, 0.0];

/// Where the picture sits inside the output, in luma pixels. All four values
/// are even so the rectangle maps onto whole chroma samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PictureRect {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// The largest rectangle with the source's aspect ratio that fits inside the
/// output, centred. A source of exactly the output size maps 1:1.
pub(crate) fn fit(src_width: u32, src_height: u32, out_width: u32, out_height: u32) -> PictureRect {
    let full = PictureRect {
        x: 0,
        y: 0,
        width: out_width,
        height: out_height,
    };
    if src_width == 0 || src_height == 0 {
        return full;
    }
    let (sw, sh) = (u64::from(src_width), u64::from(src_height));
    let (ow, oh) = (u64::from(out_width), u64::from(out_height));
    // Nearest even integer to n / d.
    let round_even = |n: u64, d: u64| 2 * ((n + d) / (2 * d));
    let (width, height) = if sw * oh >= sh * ow {
        // Source at least as wide as the output: bars above and below.
        (ow, round_even(sh * ow, sw).clamp(2, oh))
    } else {
        (round_even(sw * oh, sh).clamp(2, ow), oh)
    };
    let width = u32::try_from(width).unwrap_or(out_width);
    let height = u32::try_from(height).unwrap_or(out_height);
    PictureRect {
        x: ((out_width - width) / 2) & !1,
        y: ((out_height - height) / 2) & !1,
        width,
        height,
    }
}

/// Texture dimensions are at most 16384, so they are exact in `f32`.
fn px(value: u32) -> f32 {
    f32::from(u16::try_from(value).unwrap_or(u16::MAX))
}

/// The constant buffer of `nv12.hlsl`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Params {
    dst_origin: [f32; 2],
    inv_dst_size: [f32; 2],
}

/// Converts BGRA shader resources into pooled NV12 textures.
#[derive(Debug)]
pub(crate) struct Converter {
    immediate: ID3D11DeviceContext,
    deferred: ID3D11DeviceContext,
    vertex: ID3D11VertexShader,
    luma: ID3D11PixelShader,
    chroma: ID3D11PixelShader,
    sampler: [Option<ID3D11SamplerState>; 1],
    params: [Option<ID3D11Buffer>; 1],
    /// The rectangle currently stored in `params`.
    params_rect: Option<PictureRect>,
    out_width: u32,
    out_height: u32,
    timer: Option<GpuTimer>,
    /// Event queries, one issued after each conversion in turn, that tell
    /// when the GPU has finished it.
    finished: Vec<ID3D11Query>,
    next_finished: usize,
}

/// Names one conversion for [`Converter::is_finished`]. Valid until
/// [`FINISHED_QUERIES`] later conversions have been issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConversionId(usize);

/// More than twice the number of conversions whose source frames can be
/// outstanding at once (a frame pool has at most 8 buffers), so a query is
/// never reissued while someone still asks about its previous use.
const FINISHED_QUERIES: usize = 20;

impl Converter {
    pub(crate) fn new(
        graphics: &GraphicsDevice,
        out_width: u32,
        out_height: u32,
        timing: GpuTiming,
    ) -> Result<Self, Error> {
        let device = graphics.device();
        let vertex_code = compile(s!("vs_main"), s!("vs_5_0"))?;
        let luma_code = compile(s!("ps_luma"), s!("ps_5_0"))?;
        let chroma_code = compile(s!("ps_chroma"), s!("ps_5_0"))?;

        let mut vertex = None;
        let mut luma = None;
        let mut chroma = None;
        let mut sampler = None;
        let mut params = None;
        let mut deferred = None;
        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxAnisotropy: 1,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let params_desc = D3D11_BUFFER_DESC {
            ByteWidth: PARAMS_SIZE,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0.cast_unsigned(),
            ..Default::default()
        };
        // SAFETY: every bytecode slice, descriptor and out-pointer refers to
        // a live local for the duration of its call.
        unsafe {
            device
                .CreateVertexShader(blob_bytes(&vertex_code), None, Some(&raw mut vertex))
                .context("CreateVertexShader")?;
            device
                .CreatePixelShader(blob_bytes(&luma_code), None, Some(&raw mut luma))
                .context("CreatePixelShader(luma)")?;
            device
                .CreatePixelShader(blob_bytes(&chroma_code), None, Some(&raw mut chroma))
                .context("CreatePixelShader(chroma)")?;
            device
                .CreateSamplerState(&raw const sampler_desc, Some(&raw mut sampler))
                .context("CreateSamplerState")?;
            device
                .CreateBuffer(&raw const params_desc, None, Some(&raw mut params))
                .context("CreateBuffer(params)")?;
            device
                .CreateDeferredContext(0, Some(&raw mut deferred))
                .context("CreateDeferredContext")?;
        }
        let timer = match timing {
            GpuTiming::Off => None,
            GpuTiming::On => Some(GpuTimer::new(device)?),
        };
        let finished = (0..FINISHED_QUERIES)
            .map(|_| create_query(device, D3D11_QUERY_EVENT))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            immediate: graphics.context().clone(),
            deferred: deferred.ok_or_else(|| missing("CreateDeferredContext"))?,
            vertex: vertex.ok_or_else(|| missing("CreateVertexShader"))?,
            luma: luma.ok_or_else(|| missing("CreatePixelShader(luma)"))?,
            chroma: chroma.ok_or_else(|| missing("CreatePixelShader(chroma)"))?,
            sampler: [Some(sampler.ok_or_else(|| missing("CreateSamplerState"))?)],
            params: [Some(params.ok_or_else(|| missing("CreateBuffer(params)"))?)],
            params_rect: None,
            out_width,
            out_height,
            timer,
            finished,
            next_finished: 0,
        })
    }

    /// Fills `target` with limited-range black.
    pub(crate) fn clear_black(&self, target: &PoolSlot) {
        // SAFETY: the views belong to a live texture on this device; each
        // call is a single, state-independent immediate-context operation.
        unsafe {
            self.immediate
                .ClearRenderTargetView(target.luma[0].as_ref(), &BLACK_LUMA);
            self.immediate
                .ClearRenderTargetView(target.chroma[0].as_ref(), &BLACK_CHROMA);
        }
    }

    /// Converts `source` (a BGRA8 texture of `src_width` x `src_height`) into
    /// `target`, scaling to fit with black bars when the sizes differ, then
    /// flushes so the work is queued on the GPU. The source must not be
    /// changed by anyone until [`is_finished`](Self::is_finished) says the
    /// GPU has read it.
    pub(crate) fn convert(
        &mut self,
        source: &[Option<ID3D11ShaderResourceView>; 1],
        src_width: u32,
        src_height: u32,
        target: &PoolSlot,
    ) -> Result<ConversionId, Error> {
        let rect = fit(src_width, src_height, self.out_width, self.out_height);
        if self.params_rect != Some(rect) {
            self.upload_params(rect);
        }
        let letterboxed = rect.width != self.out_width || rect.height != self.out_height;
        let luma_viewport = D3D11_VIEWPORT {
            TopLeftX: px(rect.x),
            TopLeftY: px(rect.y),
            Width: px(rect.width),
            Height: px(rect.height),
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let chroma_viewport = D3D11_VIEWPORT {
            TopLeftX: px(rect.x / 2),
            TopLeftY: px(rect.y / 2),
            Width: px(rect.width / 2),
            Height: px(rect.height / 2),
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let recorder = &self.deferred;
        let mut commands = None;
        // SAFETY: every object bound here is a live object of this device and
        // is kept alive by the command list until it has executed. The
        // deferred context is only ever used by this function, through
        // `&mut self`. A deferred context starts from default pipeline state,
        // so the list is complete: nothing depends on the immediate context.
        unsafe {
            if letterboxed {
                recorder.ClearRenderTargetView(target.luma[0].as_ref(), &BLACK_LUMA);
                recorder.ClearRenderTargetView(target.chroma[0].as_ref(), &BLACK_CHROMA);
            }
            recorder.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            recorder.VSSetShader(&self.vertex, None);
            recorder.PSSetShaderResources(0, Some(source));
            recorder.PSSetSamplers(0, Some(&self.sampler));
            recorder.PSSetConstantBuffers(0, Some(&self.params));

            recorder.OMSetRenderTargets(Some(&target.luma), None);
            recorder.RSSetViewports(Some(&[luma_viewport]));
            recorder.PSSetShader(&self.luma, None);
            recorder.Draw(3, 0);

            recorder.OMSetRenderTargets(Some(&target.chroma), None);
            recorder.RSSetViewports(Some(&[chroma_viewport]));
            recorder.PSSetShader(&self.chroma, None);
            recorder.Draw(3, 0);

            recorder
                .FinishCommandList(false, Some(&raw mut commands))
                .context("FinishCommandList")?;
        }
        if let Some(timer) = &mut self.timer {
            timer.begin(&self.immediate);
        }
        // SAFETY: `commands` was produced by a deferred context of the same
        // device. With multithread protection on, this one call is atomic
        // with respect to other threads using the immediate context, and
        // `restore = true` puts their pipeline state back afterwards.
        unsafe {
            self.immediate.ExecuteCommandList(commands.as_ref(), true);
        }
        if let Some(timer) = &mut self.timer {
            timer.end(&self.immediate);
        }
        Ok(self.mark())
    }

    /// Marks this point in the immediate context's command stream and
    /// flushes: [`is_finished`](Self::is_finished) reports the returned id
    /// done once the GPU has executed everything issued before it, by any
    /// user of the immediate context. A conversion ends with one; a copy of
    /// a captured frame issued after its conversion needs another, so the
    /// frame is not returned to the compositor while the copy reads it.
    pub(crate) fn mark(&mut self) -> ConversionId {
        let id = ConversionId(self.next_finished);
        self.next_finished = (self.next_finished + 1) % FINISHED_QUERIES;
        if let Some(query) = self.finished.get(id.0) {
            // SAFETY: the query is a live object of the context's device.
            // An event query has no `Begin`; `End` marks this point in the
            // command stream.
            unsafe { self.immediate.End(query) };
        }
        // SAFETY: plain call on the live immediate context.
        unsafe { self.immediate.Flush() };
        id
    }

    /// True once the GPU has executed everything a conversion drew, and so
    /// no longer reads its source. Never waits and never flushes: the
    /// conversion was flushed when it was issued.
    pub(crate) fn is_finished(&self, id: ConversionId) -> bool {
        let Some(query) = self.finished.get(id.0) else {
            return true;
        };
        // An event query reports TRUE once the GPU has passed it and leaves
        // the value untouched (FALSE) until then. A failing call means the
        // device is gone: nothing will read the source any more.
        query_data::<BOOL>(&self.immediate, query).is_none_or(BOOL::as_bool)
    }

    /// GPU time of the most recent conversion whose timing has been read
    /// back, when timing is on. Each measurement is returned once.
    pub(crate) fn take_gpu_time(&mut self) -> Option<Duration> {
        self.timer.as_mut().and_then(|timer| timer.last.take())
    }

    fn upload_params(&mut self, rect: PictureRect) {
        let params = Params {
            dst_origin: [px(rect.x), px(rect.y)],
            inv_dst_size: [1.0 / px(rect.width), 1.0 / px(rect.height)],
        };
        let [Some(buffer)] = &self.params else {
            return;
        };
        // SAFETY: the buffer is a live DEFAULT-usage constant buffer of
        // exactly `size_of::<Params>()` bytes and `params` outlives the call,
        // which copies the data before returning.
        unsafe {
            self.immediate
                .UpdateSubresource(buffer, 0, None, (&raw const params).cast(), 0, 0);
        }
        self.params_rect = Some(rect);
    }
}

/// `size_of::<Params>()`: four `f32`, one 16-byte constant buffer register.
const PARAMS_SIZE: u32 = 16;
const _: () = assert!(size_of::<Params>() == PARAMS_SIZE as usize);

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob, Error> {
    let mut code = None;
    let mut messages = None;
    // SAFETY: the source pointer/length describe a live static string; the
    // entry and target names are NUL-terminated literals; both out-pointers
    // refer to live locals.
    let result = unsafe {
        D3DCompile(
            SHADER_SOURCE.as_ptr().cast(),
            SHADER_SOURCE.len(),
            s!("nv12.hlsl"),
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3
                | D3DCOMPILE_ENABLE_STRICTNESS
                | D3DCOMPILE_WARNINGS_ARE_ERRORS,
            0,
            &raw mut code,
            Some(&raw mut messages),
        )
    };
    match (result, code) {
        (Ok(()), Some(code)) => Ok(code),
        _ => Err(Error::ShaderCompile(
            messages.map_or_else(String::new, |blob| {
                String::from_utf8_lossy(blob_bytes(&blob)).into_owned()
            }),
        )),
    }
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: a blob owns `GetBufferSize()` readable bytes at
    // `GetBufferPointer()` for as long as it lives, and the returned slice
    // borrows the blob.
    unsafe {
        let pointer = blob.GetBufferPointer().cast::<u8>();
        let len = blob.GetBufferSize();
        if pointer.is_null() || len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(pointer, len)
        }
    }
}

/// Measures the GPU time of a conversion with timestamp queries.
///
/// Results arrive a few frames later, so a small ring of query sets is used
/// and each set is read (without forcing a flush) just before it is reused.
#[derive(Debug)]
struct GpuTimer {
    sets: [QuerySet; GpuTimer::SETS],
    next: usize,
    last: Option<Duration>,
}

#[derive(Debug)]
struct QuerySet {
    disjoint: ID3D11Query,
    start: ID3D11Query,
    end: ID3D11Query,
    pending: bool,
}

impl GpuTimer {
    const SETS: usize = 4;

    fn new(device: &ID3D11Device) -> Result<Self, Error> {
        let set = || -> Result<QuerySet, Error> {
            Ok(QuerySet {
                disjoint: create_query(device, D3D11_QUERY_TIMESTAMP_DISJOINT)?,
                start: create_query(device, D3D11_QUERY_TIMESTAMP)?,
                end: create_query(device, D3D11_QUERY_TIMESTAMP)?,
                pending: false,
            })
        };
        Ok(Self {
            sets: [set()?, set()?, set()?, set()?],
            next: 0,
            last: None,
        })
    }

    fn begin(&mut self, context: &ID3D11DeviceContext) {
        let Some(set) = self.sets.get_mut(self.next) else {
            return;
        };
        if set.pending {
            set.pending = false;
            if let Some(time) = set.read(context) {
                self.last = Some(time);
            }
        }
        // SAFETY: the queries are live objects of the context's device.
        unsafe {
            context.Begin(&set.disjoint);
            context.End(&set.start);
        }
    }

    fn end(&mut self, context: &ID3D11DeviceContext) {
        let Some(set) = self.sets.get_mut(self.next) else {
            return;
        };
        // SAFETY: the queries are live objects of the context's device.
        unsafe {
            context.End(&set.end);
            context.End(&set.disjoint);
        }
        set.pending = true;
        self.next = (self.next + 1) % Self::SETS;
    }
}

impl QuerySet {
    /// The elapsed GPU time, or `None` when the data is not ready yet or the
    /// counter was disjoint (frequency change, power event) in between.
    fn read(&self, context: &ID3D11DeviceContext) -> Option<Duration> {
        // `GetData` leaves the output untouched when the result is not ready
        // (S_FALSE, which the binding reports as success), so zero-initialised
        // outputs double as the "not ready" marker: a real frequency and real
        // timestamps are never zero.
        let disjoint: D3D11_QUERY_DATA_TIMESTAMP_DISJOINT = query_data(context, &self.disjoint)?;
        let start: u64 = query_data(context, &self.start)?;
        let end: u64 = query_data(context, &self.end)?;
        if disjoint.Frequency == 0 || disjoint.Disjoint.as_bool() || start == 0 || end < start {
            return None;
        }
        let nanos = u128::from(end - start) * 1_000_000_000 / u128::from(disjoint.Frequency);
        Some(Duration::from_nanos(u64::try_from(nanos).ok()?))
    }
}

fn create_query(device: &ID3D11Device, kind: D3D11_QUERY) -> Result<ID3D11Query, Error> {
    let desc = D3D11_QUERY_DESC {
        Query: kind,
        MiscFlags: 0,
    };
    let mut query = None;
    // SAFETY: `desc` and the out-pointer refer to live locals.
    unsafe { device.CreateQuery(&raw const desc, Some(&raw mut query)) }.context("CreateQuery")?;
    query.ok_or_else(|| missing("CreateQuery returned no query"))
}

/// Reads a query result of plain-data type `T` without flushing.
fn query_data<T: Default + Copy>(context: &ID3D11DeviceContext, query: &ID3D11Query) -> Option<T> {
    let mut data = T::default();
    let size = u32::try_from(size_of::<T>()).ok()?;
    // SAFETY: `data` is a live, writable `T` of `size` bytes, and callers
    // only instantiate `T` with the plain-data result type of the query.
    unsafe {
        context.GetData(
            query,
            Some((&raw mut data).cast()),
            size,
            D3D11_ASYNC_GETDATA_DONOTFLUSH.0.cast_unsigned(),
        )
    }
    .ok()?;
    Some(data)
}

#[cfg(test)]
mod tests;
