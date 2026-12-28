// HDR to SDR conversion, and encoding of HDR video.
//
// Input is scRGB (linear, BT.709 primaries, 1.0 = 80 nits) as composed by DWM. `white` is the
// scRGB value Windows uses for SDR white on this display. Dividing by it puts every SDR pixel
// back at exactly the value the application drew. Content brighter than white is compressed with
// one curve for the whole image. SDR content next to it only gets that curve if a gradual
// transition connects both, as in the glow around a lamp. Otherwise dark rings would surround
// every highlight. A bilateral grid finds these connections: its cells are tiles of the image,
// split into levels of brightness.

cbuffer Params : register(b0)
{
    int2  src_origin;   // top left of the crop in the source texture
    int2  src_size;     // crop size in pixels
    int2  dst_size;     // output size in pixels
    int2  tiles;        // grid size
    float white;        // scRGB value of SDR white
    float knee;         // gamma encoded value where compression starts
    float adapt;        // temporal blend towards the new grid (1 = replace)
    uint  mode;         // SDR_COPY, SDR_FROM_HDR or HDR
};

Texture2D<float4> src : register(t0);
// The levels of the grid lie below each other in these textures.
Texture2D<float>  grid_in : register(t1);
Texture2D<float>  grid_prev : register(t2);
Texture2D<uint>   global_in : register(t3);
Texture2D<float2> cells_in : register(t4);
RWTexture2D<float> grid_out : register(u0);
RWTexture2D<uint> global_out : register(u1);
RWTexture2D<float2> cells_out : register(u2);
SamplerState linear_clamp : register(s0);

static const uint SDR_COPY = 0;       // source holds encoded SDR
static const uint SDR_FROM_HDR = 1;   // scRGB source, tone mapped
static const uint HDR = 2;            // scRGB source, output in BT.2020 PQ

static const int TILE = 16;           // also in gpu.rs
static const int LEVELS = 8;          // also in gpu.rs
static const int WHITE_LEVEL = 3;     // the level of SDR white, level 0 is the knee
static const float REACH = 24;        // tiles until the highlight curve has faded out

// Limits a colour to what the conversion can handle.
float3 fit(float3 c)
{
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

float3 load_linear(int2 p)
{
    p = clamp(p, int2(0, 0), src_size - 1) + src_origin;
    return fit(src.Load(int3(p, 0)).rgb / white);
}

float3 encode_srgb(float3 c)
{
    return c <= 0.0031308 ? c * 12.92 : 1.055 * pow(abs(c), 1.0 / 2.4) - 0.055;
}

float max3(float3 c) { return max(c.r, max(c.g, c.b)); }

// The curve works on gamma encoded values.
float encode(float m)
{
    // Half float rounding can leave SDR white a hair above 1.
    return m > 1 && m <= 1.01 ? 1 : pow(m, 1 / 2.2);
}

float level_of(float x) { return clamp((x - knee) / (1 - knee) * WHITE_LEVEL, 0, LEVELS - 1); }

float global_peak() { return max(encode(asfloat(global_in.Load(int3(0, 0, 0)))), 1); }

// Whether a colour is an 8-bit one, as all colours of SDR windows are. HDR content rarely hits
// these values in all three channels at once. Half floats are up to 0.11 levels away from them.
bool is_sdr_colour(float3 c)
{
    float3 v = encode_srgb(c) * 255;
    return all(v < 255.5) && all(abs(v - round(v)) < 0.13);
}

// Counts the pixels of every cell, and in the first level also those with SDR colours.
[numthreads(8, 8, 1)]
void cs_count(uint3 id : SV_DispatchThreadID)
{
    int2 tile = id.xy;
    if (any(tile >= tiles)) return;
    float count[LEVELS], sdr = 0, m = 0, above = 0;
    int i;
    [unroll] for (i = 0; i < LEVELS; i++) count[i] = 0;
    [loop] for (int y = 0; y < TILE; y++)
        [unroll] for (int x = 0; x < TILE; x++)
        {
            int2 p = tile * TILE + int2(x, y);
            if (any(p >= src_size)) continue;
            float3 r = src.Load(int3(p + src_origin, 0)).rgb / white;
            float3 c = fit(r);
            float v = max3(c);
            m = max(m, v);
            // More than 1.01 where `hdr::has_content` finds a pixel.
            above = max(above, max(min(r.r, min(r.g, r.b)), max3(r) * 1.01 / 1.25));
            sdr += is_sdr_colour(c) ? 1 : 0;
            float e = encode(v);
            if (e <= knee) continue;
            float level = level_of(e);
            int low = (int)level;
            count[low] += 1 - frac(level);
            count[min(low + 1, LEVELS - 1)] += frac(level);
        }
    int2 size = min(src_size - tile * TILE, TILE);
    float area = size.x * size.y;
    [unroll] for (i = 0; i < LEVELS; i++)
        cells_out[int2(tile.x, tile.y + i * tiles.y)] = float2(count[i], sdr) / area;
    InterlockedMax(global_out[uint2(0, 0)], asuint(m));   // positive floats order like uints
    InterlockedMax(global_out[uint2(1, 0)], asuint(above));
}

float2 cell(int2 tile, int level)
{
    return cells_in.Load(int3(clamp(tile, 0, tiles - 1) + int2(0, level * tiles.y), 0));
}

// How well a cell passes the curve on. Edges put few pixels into the levels between both sides.
// SDR windows do not take part at all, so that a page keeps its colours next to a bright picture.
// They fill blocks of at least 3x3 tiles, single tiles can look like them by chance.
[numthreads(8, 8, 1)]
void cs_connect(uint3 id : SV_DispatchThreadID)
{
    int2 tile = id.xy;
    // Without highlights there is no curve to spread.
    if (any(tile >= tiles) || global_peak() <= 1) return;
    bool window = false;
    [loop] for (int y = -1; y <= 1; y++)
        [loop] for (int x = -1; x <= 1; x++)
        {
            float least = 1;
            [unroll] for (int i = 0; i < 9; i++)
                least = min(least, cell(tile + int2(x, y) + int2(i % 3, i / 3) - 1, 0).y);
            window = window || least > 0.65;
        }
    [unroll] for (int level = 0; level < LEVELS; level++)
    {
        float2 c = cell(tile, level);
        float open = window && level <= WHITE_LEVEL ? 0 : c.x;
        int2 p = int2(tile.x, tile.y + level * tiles.y);
        cells_out[p] = float2(c.x, smoothstep(0.04, 0.2, open));
        grid_out[p] = 0;
    }
}

// Everything brighter than SDR white needs the curve in any case. All of it gets the same one,
// so that brighter areas stay brighter. It passes on as much as `cs_connect` found.
float own_weight(int level) { return level > WHITE_LEVEL ? 1 : 0; }

float passed_on(int2 tile, int level)
{
    if (any(tile < 0) || any(tile >= tiles) || level < 0 || level >= LEVELS) return 0;
    if (level > WHITE_LEVEL) return cell(tile, level).y;
    return grid_in.Load(int3(tile.x, tile.y + level * tiles.y, 0));
}

// One step of spreading the curve to connected cells.
void spread(int2 tile, int2 a, int2 b, float distance)
{
    if (any(tile >= tiles) || global_peak() <= 1) return;
    [loop] for (int level = 0; level <= WHITE_LEVEL; level++)
    {
        float2 c = cell(tile, level);
        float w = 0;
        if (c.y > 0)
        {
            w = max(passed_on(tile, level - 1), passed_on(tile, level + 1));
            [loop] for (int d = -1; d <= 1; d++)
            {
                float side = max(max(passed_on(tile + a, level + d), passed_on(tile - a, level + d)),
                                 max(passed_on(tile + b, level + d), passed_on(tile - b, level + d)));
                w = max(w, side - distance / REACH);
            }
            w = min(w, c.y);
        }
        grid_out[int2(tile.x, tile.y + level * tiles.y)] = w;
    }
}

[numthreads(8, 8, 1)]
void cs_spread(uint3 id : SV_DispatchThreadID) { spread(id.xy, int2(1, 0), int2(0, 1), 1); }

[numthreads(8, 8, 1)]
void cs_spread_diagonal(uint3 id : SV_DispatchThreadID) { spread(id.xy, int2(1, 1), int2(1, -1), 1.414); }

// Smooths the steps between tiles, counting every pixel alike. The result is the share of the
// range between knee and peak that lies below SDR white: 1 leaves colours as they are.
[numthreads(8, 8, 1)]
void cs_smooth(uint3 id : SV_DispatchThreadID)
{
    int2 tile = id.xy;
    if (any(tile >= tiles)) return;
    float peak = global_peak();
    [loop] for (int level = 0; level < LEVELS; level++)
    {
        float sum = 0, weight = 0, own = own_weight(level);
        [loop] for (int y = -1; y <= 1; y++)
            [loop] for (int x = -1; x <= 1; x++)
            {
                float n = cell(tile + int2(x, y), level).x * (2 - abs(x)) * (2 - abs(y));
                sum += n * max(passed_on(clamp(tile + int2(x, y), 0, tiles - 1), level), own);
                weight += n;
            }
        int3 p = int3(tile.x, tile.y + level * tiles.y, 0);
        // Without highlights the other passes did not write anything.
        float w = peak > 1 && weight > 0 ? sum / weight : own;
        float room = 1 + ((1 - knee) / (peak - knee) - 1) * w;
        grid_out[p.xy] = adapt < 1 ? lerp(grid_prev.Load(p), room, adapt) : room;
    }
}

float grid_level(float2 tile, int level)
{
    // Stay half a texel away from the levels above and below.
    float y = clamp(tile.y, 0.5, tiles.y - 0.5) + level * tiles.y;
    return grid_in.SampleLevel(linear_clamp, float2(tile.x, y) / float2(tiles.x, tiles.y * LEVELS), 0);
}

float3 tonemap(int2 p)
{
    float3 c = load_linear(p);
    float m = max3(c);
    float x = encode(m);
    if (x > knee)
    {
        float level = level_of(x);
        float2 tile = (p + 0.5) / TILE;
        float room = lerp(grid_level(tile, (int)level), grid_level(tile, min((int)level + 1, LEVELS - 1)), frac(level));
        if (room < 0.9999)
        {
            // Rational shoulder in a perceptual (gamma) domain so highlights keep visible steps:
            // slope 1 at the knee, 1.0 at the peak. Scaling all channels alike keeps the hue.
            float t = min((x - knee) / (1 - knee) * room, 1);
            c *= pow(knee + (1 - knee) * (t / room / (1 + (1 / room - 1) * t)), 2.2) / m;
        }
    }
    return encode_srgb(saturate(c));
}

static const float3x3 BT709_TO_BT2020 =
{
    0.627404, 0.329283, 0.043313,
    0.069097, 0.919540, 0.011362,
    0.016391, 0.088013, 0.895595,
};

// SMPTE ST 2084 with absolute brightness.
float3 encode_pq(float3 nits)
{
    float3 y = pow(saturate(nits / 10000.0), 2610.0 / 16384.0);
    return pow((3424.0 / 4096.0 + 2413.0 / 128.0 * y) / (1.0 + 2392.0 / 128.0 * y), 2523.0 / 32.0);
}

float3 source_pixel(int2 p)
{
    if (mode == SDR_FROM_HDR) return tonemap(p);
    float3 c = src.Load(int3(clamp(p, int2(0, 0), src_size - 1) + src_origin, 0)).rgb;
    return mode == HDR ? encode_pq(mul(BT709_TO_BT2020, (c == c) ? c : 0) * 80.0) : c;
}

float3 output_pixel(int2 p)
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
    return float4(output_pixel((int2)pos.xy), 1);
}

float luma(float3 c)
{
    return dot(c, mode == HDR ? float3(0.2627, 0.6780, 0.0593) : float3(0.2126, 0.7152, 0.0722));
}

// Limited range, written straight into the planes of an NV12 or, for HDR, a P010 texture. The
// latter keeps 10-bit values in the upper bits of 16-bit samples.
float ps_luma(float4 pos : SV_Position) : SV_Target
{
    float y = luma(output_pixel((int2)pos.xy));
    return mode == HDR ? round(64.0 + 876.0 * y) * 64.0 / 65535.0 : (16.0 + 219.0 * y) / 255.0;
}

float2 ps_chroma(float4 pos : SV_Position) : SV_Target
{
    int2 p = (int2)pos.xy * 2;
    float3 c = (output_pixel(p) + output_pixel(p + int2(1, 0)) + output_pixel(p + int2(0, 1)) + output_pixel(p + int2(1, 1))) / 4;
    float y = luma(c);
    if (mode == HDR)
        return round(512.0 + 896.0 * float2((c.b - y) / 1.8814, (c.r - y) / 1.4746)) * 64.0 / 65535.0;
    return float2(128.0 + 224.0 * (c.b - y) / 1.8556, 128.0 + 224.0 * (c.r - y) / 1.5748) / 255.0;
}
