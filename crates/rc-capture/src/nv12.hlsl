// BGRA8 (gamma-encoded SDR desktop) to NV12, BT.709 limited range.
//
// Two passes over one full-screen triangle: `ps_luma` into the R8 view of the
// NV12 texture, `ps_chroma` into its R8G8 view (half resolution). The picture
// may occupy only part of the output (letterbox); the viewport restricts
// rasterisation to that rectangle and `dst_origin`/`inv_dst_size` map an
// output position back to a source texture coordinate.

cbuffer Params : register(b0)
{
    float2 dst_origin;   // top-left of the picture in the output, luma pixels
    float2 inv_dst_size; // 1 / picture size, luma pixels
};

Texture2D<float4> src : register(t0);
SamplerState smp : register(s0); // bilinear, clamp

// BT.709 (Kr 0.2126, Kb 0.0722), scaled to 8-bit studio range. The results
// are 8-bit code values (Y 16..235, C 16..240) as real numbers.
static const float3 K_Y  = float3(0.2126, 0.7152, 0.0722) * 219.0;
static const float3 K_CB = float3(-0.2126 / 1.8556, -0.7152 / 1.8556, 0.5) * 224.0;
static const float3 K_CR = float3(0.5, -0.7152 / 1.5748, -0.0722 / 1.5748) * 224.0;

// Rounds a code value to the nearest integer here, in float32, and returns
// the exact UNORM for it. Left to itself the output merger's float-to-UNORM
// conversion is only accurate to about 0.6 of a code value (the Direct3D
// tolerance; 0.62 measured on this GPU), which shows up as 4-5 % of samples
// being one code value off. An exact k/255 lands in the middle of its bin.
float quantise(float code) { return floor(code + 0.5) / 255.0; }
float2 quantise(float2 code) { return floor(code + 0.5) / 255.0; }

float4 vs_main(uint id : SV_VertexID) : SV_Position
{
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}

float ps_luma(float4 pos : SV_Position) : SV_Target
{
    float2 uv = (pos.xy - dst_origin) * inv_dst_size;
    float3 rgb = src.SampleLevel(smp, uv, 0).rgb;
    return quantise(dot(rgb, K_Y) + 16.0);
}

// 4:2:0 with "left" chroma siting (MPEG-2 / H.264 / AV1 default): a chroma
// sample sits on the even luma column and midway between its two luma rows.
// `pos` is the chroma pixel centre, so in luma pixels the site is
// (2*pos.x - 0.5, 2*pos.y). Two bilinear taps half a luma pixel either side
// give horizontal weights 1/4, 1/2, 1/4 over columns 2i-1, 2i, 2i+1 and equal
// weights over the two rows.
float2 ps_chroma(float4 pos : SV_Position) : SV_Target
{
    float2 site = pos.xy * 2.0 - dst_origin;
    float3 a = src.SampleLevel(smp, float2(site.x - 1.0, site.y) * inv_dst_size, 0).rgb;
    float3 b = src.SampleLevel(smp, site * inv_dst_size, 0).rgb;
    float3 rgb = (a + b) * 0.5;
    return quantise(float2(dot(rgb, K_CB), dot(rgb, K_CR)) + 128.0);
}
