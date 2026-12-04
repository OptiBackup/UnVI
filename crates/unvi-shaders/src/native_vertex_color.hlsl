#ifndef TRANSFORM_REGISTER
#define TRANSFORM_REGISTER b5
#endif

cbuffer Transform : register(TRANSFORM_REGISTER, space1) {
    float4 rowX;
    float4 rowY;
};

struct ColoredVertex {
    float4 color : COLOR0;
    float4 position : SV_Position;
};

ColoredVertex VSMain(float4 color : COLOR0, float2 position : POSITION0) {
    ColoredVertex output;
    float x = mad(rowX.x, position.x, mad(rowX.y, position.y, rowX.w));
    float y = mad(rowY.x, position.x, mad(rowY.y, position.y, rowY.w));
    output.position = float4(x, y, 0.0, 1.0);
    output.color = color;
    return output;
}

// The original color export uses packed half precision with round toward zero.
float ExportChannel(float value) {
    uint bits = f32tof16(value);
    if (!isnan(value) && !isinf(value) && abs(f16tof32(bits)) > abs(value))
        bits -= 1;
    return f16tof32(bits);
}

float4 ExportColor(float4 color) {
    return float4(ExportChannel(color.r), ExportChannel(color.g),
                  ExportChannel(color.b), ExportChannel(color.a));
}

float4 PSMain(float4 color : COLOR0) : SV_Target0 {
    return ExportColor(color);
}

float LegacyMultiply(float a, float b) {
    // The original multiply defines zero times infinity as zero.
    return (a == 0.0 || b == 0.0) ? 0.0 : a * b;
}

float4 PSMul(float4 color : COLOR0) : SV_Target0 {
    return ExportColor(float4(LegacyMultiply(color.r, color.a),
                              LegacyMultiply(color.g, color.a),
                              LegacyMultiply(color.b, color.a), color.a));
}
