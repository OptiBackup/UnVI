// Test-only pixels encode interpolated UV and vertex color.
#define ROOT "RootFlags(ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT)"
float4 PSColor(float4 position : SV_Position, float4 color : COLOR0, float2 uv : TEXCOORD0) : SV_Target0 {
    return float4(uv, color.r, 1);
}

float4 PSUV(float4 position : SV_Position, float2 uv : TEXCOORD0) : SV_Target0 {
    return float4(uv, 0, 1);
}
