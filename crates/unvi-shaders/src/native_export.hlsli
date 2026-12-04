// Color export helpers shared by the hand-written title passes.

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

// The original multiply defines zero times infinity as zero.
float LegacyMultiply(float a, float b) {
    return (a == 0.0 || b == 0.0) ? 0.0 : a * b;
}
