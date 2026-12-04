// Title 2D fills: a position moved by two constant rows, filled with one constant color.
// Rewritten by hand from the title's GFX10 code (see native_rect.rs for the originals).

// Root table slots as UnVI exposes them (see unvi-graphics root_slots): slot 0 as
// a structured buffer of transform rows or as constants, slot 1 as the fill constants.
StructuredBuffer<float4> rows : register(t0, space100);
cbuffer RowConstants : register(b0, space200) {
    float4 rowX;
    float4 rowY;
};
cbuffer Fill : register(b1, space200) {
    float4 fill;
};

#ifndef DEPTH
#define DEPTH 0.0
#endif

float2 Transform(float4 x, float4 y, float2 position) {
    return float2(mad(x.x, position.x, mad(x.y, position.y, x.w)),
                  mad(y.x, position.x, mad(y.y, position.y, y.w)));
}

// One rectangle: rows 0 and 1 of the slot 0 buffer.
float4 VSRows(float2 position : POSITION0) : SV_Position {
    return float4(Transform(rows[0], rows[1], position), 0.0, 1.0);
}

// One rectangle: slot 0 constants; depth 0 or 1.
float4 VSRowConstants(float2 position : POSITION0) : SV_Position {
    return float4(Transform(rowX, rowY, position), DEPTH, 1.0);
}

// Many rectangles: rows 2 * COLOR1 and the next.
float4 VSIndexed(float2 position : POSITION0, uint row : COLOR1) : SV_Position {
    return float4(Transform(rows[row * 2], rows[row * 2 + 1], position), 0.0, 1.0);
}

#include "native_export.hlsli"

float4 PSFill() : SV_Target0 {
    return ExportColor(fill);
}

float4 PSFillMul() : SV_Target0 {
    return ExportColor(float4(LegacyMultiply(fill.r, fill.a), LegacyMultiply(fill.g, fill.a),
                              LegacyMultiply(fill.b, fill.a), fill.a));
}
