// Converts HDR screenshots to the samples of their PNG file, BT.2020 PQ with 12 bits. Gives the
// same bits as `hdr::convert`: `precise` keeps the order and the rounding of the calculations.

cbuffer Params : register(b0)
{
    uint2 origin;       // top left of the region in the source texture
    uint2 size;         // of the region in pixels
    uint  row;          // bytes per row of the result
    float factor;       // brings the SDR white of this monitor to that of the picture
    uint  all_above;    // limits of `hdr::has_content` as float bits
    uint  one_above;
};

Texture2D<float4> src : register(t0);
Buffer<uint> samples : register(t1);        // by the half float bits of the brightness in nits
RWByteAddressBuffer result : register(u0);  // see `gpu::Samples`

// The bits of the nearest half float, ties to even. Only for positive values.
uint3 to_half(float3 v)
{
    v = min(v, 65504);
    // Shaders treat the smallest floats as zero. This gives their bits without making them.
    uint3 bits = v < 0.00006103515625 ? (uint3)round(v * 137438953472.0) : asuint(v) - (112 << 23);
    return (bits + 0xfff + ((bits >> 13) & 1)) >> 13;
}

float3 from_half(uint3 h) { return h < 0x400 ? h / 16777216.0 : asfloat((h << 13) + (112 << 23)); }

[numthreads(4, 16, 1)]
void cs_samples(uint3 id : SV_DispatchThreadID)
{
    // Eight pixels give whole words.
    uint2 first = uint2(id.x * 8, id.y);
    if (any(first >= size)) return;
    uint high[6] = { 0, 0, 0, 0, 0, 0 }, low[3] = { 0, 0, 0 };
    bool bright = false;
    [loop] for (uint i = 0; i < 8; i++)
    {
        if (first.x + i >= size.x) break;
        // Compared as integers, which no compiler simplifies: positive floats order like them.
        uint3 bits = asuint(src.Load(int3(origin + first + uint2(i, 0), 0)).rgb);
        bool3 valid = bits <= 0x7f800000;
        bright = bright || all(valid && bits > all_above) || any(valid && bits > one_above);
        // No NaN and no infinity.
        precise float3 c = (bits & 0x7fffffff) > 0x7f800000 ? 0 : clamp(asfloat(bits), -65536, 65536);
        if (factor != 1)
        {
            precise float3 scaled = c * factor;
            c = from_half(to_half(abs(scaled))) * (scaled < 0 ? -1 : 1);
        }
        precise float3 light = float3(
            0.627404 * c.r + 0.329283 * c.g + 0.043313 * c.b,
            0.069097 * c.r + 0.919540 * c.g + 0.011362 * c.b,
            0.016391 * c.r + 0.088013 * c.g + 0.895595 * c.b);
        precise float3 nits = max(light, 0) * 80;
        uint3 at = to_half(nits);
        [unroll] for (uint j = 0; j < 3; j++)
        {
            uint n = i * 3 + j, s = samples[at[j]];
            high[n / 4] |= (s >> 4) << (n % 4 * 8);
            low[n / 8] |= (s & 15) << (n % 8 / 2 * 8 + (n % 2 == 0 ? 4 : 0));
        }
    }
    uint start = id.y * row, blocks = (size.x + 7) / 8;
    result.Store4(start + id.x * 24, uint4(high[0], high[1], high[2], high[3]));
    result.Store2(start + id.x * 24 + 16, uint2(high[4], high[5]));
    result.Store3(start + blocks * 24 + id.x * 12, uint3(low[0], low[1], low[2]));
    if (bright) result.Store(size.y * row, 1);
}
