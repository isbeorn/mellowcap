// HDR to SDR conversion.
//
// Input is scRGB (linear, BT.709 primaries, 1.0 = 80 nits) as composed by DWM. `white` is the
// scRGB value Windows uses for SDR white on this display. Dividing by it puts every SDR pixel
// back at exactly the value the application drew. Content brighter than white is compressed with
// one curve for the whole image, applied only around the 8x8 tiles that contain such content,
// so SDR UI stays bit exact.

cbuffer Params : register(b0)
{
    int2  src_origin;   // top left of the crop in the source texture
    int2  src_size;     // crop size in pixels
    int2  dst_size;     // output size in pixels
    int2  tiles;        // peak map size
    float white;        // scRGB value of SDR white
    float knee;         // gamma encoded value where compression starts
    float adapt;        // temporal blend towards the new peak map (1 = replace)
    uint  linear_src;   // 1 = scRGB float source, 0 = already encoded SDR
};

Texture2D<float4> src : register(t0);
Texture2D<float>  peak_in : register(t1);
Texture2D<uint>   global_in : register(t3);
RWTexture2D<float> peak_out : register(u0);
RWTexture2D<uint> global_out : register(u1);
SamplerState linear_clamp : register(s0);

static const int TILE = 8;

float3 load_linear(int2 p)
{
    p = clamp(p, int2(0, 0), src_size - 1) + src_origin;
    float3 c = src.Load(int3(p, 0)).rgb / white;
    c = (c == c) ? c : 0;                         // NaN guard
    c = min(c, 10000.0 / 80.0);
    // Colours outside BT.709 have negative components: desaturate just enough to fit.
    float lo = min(c.r, min(c.g, c.b));
    if (lo < 0)
    {
        float y = max(dot(c, float3(0.2126, 0.7152, 0.0722)), 0);
        c = max(y + (c - y) * (y / max(y - lo, 1e-6)), 0);
    }
    return c;
}

float max3(float3 c) { return max(c.r, max(c.g, c.b)); }

[numthreads(8, 8, 1)]
void cs_peak(uint3 id : SV_DispatchThreadID)
{
    if (any((int2)id.xy >= tiles)) return;
    float m = 0;
    [loop] for (int y = 0; y < TILE; y++)
        [loop] for (int x = 0; x < TILE; x++)
        {
            int2 p = (int2)id.xy * TILE + int2(x, y);
            if (all(p < src_size)) m = max(m, max3(load_linear(p)));
        }
    // Half float rounding can leave SDR white a hair above 1.
    m = m <= 1.01 ? 1.0 : m;
    peak_out[id.xy] = m;
    InterlockedMax(global_out[uint2(0, 0)], asuint(m));   // positive floats order like uints
}

[numthreads(8, 8, 1)]
void cs_dilate(uint3 id : SV_DispatchThreadID)
{
    if (any((int2)id.xy >= tiles)) return;
    float m = 1;
    [loop] for (int y = -4; y <= 4; y++)
        [loop] for (int x = -4; x <= 4; x++)
            m = max(m, peak_in.Load(int3(clamp((int2)id.xy + int2(x, y), int2(0, 0), tiles - 1), 0)));
    // Fade the global peak in as the neighbourhood rises above white. Never below m.
    float peak = asfloat(global_in.Load(int3(0, 0, 0)));
    float w = saturate((m - 1) / max(min(0.5, peak - 1), 1e-4));
    peak_out[id.xy] = 1 + (peak - 1) * w;
}

Texture2D<float> peak_prev : register(t2);

[numthreads(8, 8, 1)]
void cs_smooth(uint3 id : SV_DispatchThreadID)
{
    if (any((int2)id.xy >= tiles)) return;
    float sum = 0, weight = 0;
    [loop] for (int y = -3; y <= 3; y++)
        [loop] for (int x = -3; x <= 3; x++)
        {
            float w = (4 - abs(x)) * (4 - abs(y));
            sum += w * peak_in.Load(int3(clamp((int2)id.xy + int2(x, y), int2(0, 0), tiles - 1), 0));
            weight += w;
        }
    float p = sum / weight;
    peak_out[id.xy] = adapt < 1 ? lerp(peak_prev.Load(int3(id.xy, 0)), p, adapt) : p;
}

float3 encode_srgb(float3 c)
{
    return c <= 0.0031308 ? c * 12.92 : 1.055 * pow(abs(c), 1.0 / 2.4) - 0.055;
}

float3 tonemap(int2 p)
{
    float3 c = load_linear(p);
    float m = max3(c);
    float peak = peak_in.SampleLevel(linear_clamp, (p + 0.5) / (tiles * (float)TILE), 0);
    if (peak > 1.0)
    {
        // Rational shoulder in a perceptual (gamma) domain so highlights keep visible steps:
        // slope 1 at the knee, 1.0 at the local peak. Scaling all channels alike keeps the hue.
        float x = pow(m, 1.0 / 2.2);
        float p1 = pow(peak, 1.0 / 2.2);
        if (x > knee)
        {
            float s = (p1 - knee) / (1 - knee);
            float t = saturate((x - knee) / (p1 - knee));
            c *= pow(knee + (1 - knee) * (s * t / (1 + (s - 1) * t)), 2.2) / m;
        }
    }
    return encode_srgb(saturate(c));
}

float3 source_pixel(int2 p)
{
    if (linear_src) return tonemap(p);
    return src.Load(int3(clamp(p, int2(0, 0), src_size - 1) + src_origin, 0)).rgb;
}

float3 sdr_pixel(int2 p)
{
    if (all(src_size == dst_size)) return source_pixel(p);
    // Downscale for oversized recordings: four samples spread over the source footprint.
    float2 f = (float2)src_size / dst_size;
    float2 o = p * f;
    return (source_pixel((int2)(o + f * float2(0.25, 0.25))) + source_pixel((int2)(o + f * float2(0.75, 0.25)))
          + source_pixel((int2)(o + f * float2(0.25, 0.75))) + source_pixel((int2)(o + f * float2(0.75, 0.75)))) / 4;
}

float4 vs_main(uint id : SV_VertexID) : SV_Position
{
    return float4(id == 1 ? 3 : -1, id == 2 ? -3 : 1, 0, 1);
}

float4 ps_rgb(float4 pos : SV_Position) : SV_Target
{
    return float4(sdr_pixel((int2)pos.xy), 1);
}

// BT.709 limited range, written straight into the planes of an NV12 texture.
float ps_luma(float4 pos : SV_Position) : SV_Target
{
    float3 c = sdr_pixel((int2)pos.xy);
    return (16.0 + 219.0 * dot(c, float3(0.2126, 0.7152, 0.0722))) / 255.0;
}

float2 ps_chroma(float4 pos : SV_Position) : SV_Target
{
    int2 p = (int2)pos.xy * 2;
    float3 c = (sdr_pixel(p) + sdr_pixel(p + int2(1, 0)) + sdr_pixel(p + int2(0, 1)) + sdr_pixel(p + int2(1, 1))) / 4;
    float y = dot(c, float3(0.2126, 0.7152, 0.0722));
    return float2(128.0 + 224.0 * (c.b - y) / 1.8556, 128.0 + 224.0 * (c.r - y) / 1.5748) / 255.0;
}
