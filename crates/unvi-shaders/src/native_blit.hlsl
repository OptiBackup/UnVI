// Title textured copies: a quad moved by two constant rows, sampling one texture.
// Rewritten by hand from the title's GFX10 code (see native_blit.rs for the originals).

#include "native_export.hlsli"

// Root table slot 0 is the texture, slot 1 the rows (see unvi-graphics root_slots).
Texture2D<float4> source : register(t0, space100);
cbuffer Rows : register(b1, space200) {
    float4 rows[4096];
};
// Root constants (parameter 1, see unvi-graphics root_slots): the first selects
// the sampler in the bound sampler heap.
cbuffer Samplers : register(b0, space901) {
    uint samplerIndex;
};

struct Vertex {
    float2 uv : TEXCOORD0;
    float4 position : SV_Position;
};

float2 Transform(uint first, float2 position) {
    float4 x = rows[first];
    float4 y = rows[first + 1];
    return float2(mad(x.x, position.x, mad(x.y, position.y, x.w)),
                  mad(y.x, position.x, mad(y.y, position.y, y.w)));
}

Vertex Output(float2 uv, float2 position) {
    Vertex output;
    output.uv = uv;
    output.position = float4(position, 0.0, 1.0);
    return output;
}

// Rows 0 and 1 place the quad; the texture coordinate comes with the vertex.
Vertex VSBlit(float2 uv : TEXCOORD0, float2 position : POSITION0) {
    return Output(uv, Transform(0, position));
}

// Rows 0 and 1 place the quad; rows 2 and 3 map the same position to the texture.
Vertex VSBlitMapped(float2 position : POSITION0) {
    return Output(Transform(2, position), Transform(0, position));
}

// Rows 2 * COLOR1 and the next place each quad of a batch.
Vertex VSBlitIndexed(float2 uv : TEXCOORD0, float2 position : POSITION0, uint quad : COLOR1) {
    return Output(uv, Transform(quad * 2, position));
}

float4 Sample(float2 uv) {
    SamplerState linearOrPoint = SamplerDescriptorHeap[samplerIndex];
    return source.Sample(linearOrPoint, uv);
}

float4 PSBlit(float2 uv : TEXCOORD0) : SV_Target0 {
    return ExportColor(Sample(uv));
}

float4 PSBlitMul(float2 uv : TEXCOORD0) : SV_Target0 {
    float4 color = Sample(uv);
    return ExportColor(float4(LegacyMultiply(color.r, color.a), LegacyMultiply(color.g, color.a),
                              LegacyMultiply(color.b, color.a), color.a));
}
