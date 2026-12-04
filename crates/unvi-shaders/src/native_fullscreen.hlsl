// Title fullscreen passes, rewritten by hand from the title's GFX10 code
// (see native_fullscreen.rs for the originals). Table slots and samplers as
// UnVI exposes them (unvi-graphics root_slots): slot n is t{n} space100 or
// b{n} space200; RAGE's inline samplers are s0 (linear) and s1 (point), space400.

#include "native_export.hlsli"

SamplerState linearClamp : register(s0, space400);
SamplerState pointClamp : register(s1, space400);

struct Fullscreen {
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
};

// One triangle over the screen from the vertex index: uv (0,0), (2,0), (0,2).
Fullscreen VSFullscreen(uint id : SV_VertexID) {
    float u = (float)(id & 2);
    float v = (float)((id << 1) & 2);
    Fullscreen output;
    output.position = float4(u * 2.0 - 1.0, v * -2.0 + 1.0, 0.0, 1.0);
    output.uv = float2(u, v);
    return output;
}

// Depth-dependent blur over the scene color (PS 2-2392-789375cbef747223).
StructuredBuffer<float2> blurTaps : register(t0, space100);  // offset, weight
StructuredBuffer<int> blurRanges : register(t1, space100);   // first tap of each size
Texture2D<float4> blurMaskA : register(t2, space100);
Texture2D<float> sceneDepth : register(t3, space100);
Texture2D<float2> blurMaskB : register(t4, space100);
Texture2D<float4> sceneColor : register(t5, space100);
// Rows by byte offset / 16: 0x00 tap scale (x) and size count + 3 (w); 0x14 strength;
// 0x68/0x6c depth projection; 0x70 focus range (x, y) and mip (z), 0x7c channel mask;
// 0x80 invert flag (x) and mask scale (z, w); 0x90 mask offset.
cbuffer BlurConstants : register(b6, space200) {
    float4 c[10];
};

float LinearDepth(float depth) {
    return c[6].z / (c[6].w + 1.0 - depth);
}

float Smooth(float t) {
    return t * t * (3.0 - 2.0 * t);
}

float4 PSDepthBlur(float4 position : SV_Position, float2 uv : TEXCOORD0) : SV_Target0 {
    float2 maskUv = float2(mad(c[8].z, uv.x, c[9].x), mad(c[8].w, uv.y, c[9].y));
    uint channels = asuint(c[7].w);
    float4 a = blurMaskA.SampleLevel(linearClamp, maskUv, 0);
    float2 b = blurMaskB.SampleLevel(linearClamp, maskUv, 0);
    float mask = max(max(max((channels & 1) * a.x, ((channels >> 1) & 1) * a.y),
                         max(((channels >> 2) & 1) * a.z, ((channels >> 3) & 1) * a.w)),
                     max(((channels >> 4) & 1) * b.x, ((channels >> 5) & 1) * b.y));
    mask = c[8].x != 0.0 ? saturate(1.0 - mask) : saturate(mask);
    mask = saturate(mask * c[1].y);

    float3 color = 0.0;
    if (mask < 0.0001) {
        color = sceneColor.SampleLevel(pointClamp, uv, 0).rgb;
    } else {
        int size = (int)(mask * 0.5 * (c[0].w - 3.0));
        int first = blurRanges[size];
        int last = blurRanges[size + 1];
        bool focused = c[7].x == c[7].y;
        float center = focused ? 0.0 : LinearDepth(sceneDepth.SampleLevel(pointClamp, uv, 0));
        float3 middle = sceneColor.SampleLevel(linearClamp, uv, c[7].z).rgb;
        float range = 1.0 / (c[7].y - c[7].x);
        for (int tap = first; tap < last; tap++) {
            float2 entry = blurTaps[tap];
            float2 right = float2(uv.x + c[0].x * entry.x, uv.y);
            float2 left = float2(uv.x - c[0].x * entry.x, uv.y);
            float3 r = sceneColor.SampleLevel(linearClamp, right, c[7].z).rgb;
            float3 l = sceneColor.SampleLevel(linearClamp, left, c[7].z).rgb;
            float wr = 0.0;
            float wl = 0.0;
            if (!focused) {
                float dr = LinearDepth(sceneDepth.SampleLevel(pointClamp, right, 0)) - center;
                float dl = LinearDepth(sceneDepth.SampleLevel(pointClamp, left, 0)) - center;
                wr = Smooth(saturate((abs(dr) - c[7].x) * range));
                wl = Smooth(saturate((abs(dl) - c[7].x) * range));
            }
            // Pull each tap toward the center where it lies at another depth.
            color += (r + l + wr * (middle - r) + wl * (middle - l)) * entry.y;
        }
    }
    return ExportColor(float4(color, 1.0));
}
