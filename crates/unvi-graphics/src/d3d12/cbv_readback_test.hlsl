// Physical test only: read the first and last original-size constant vectors.
#define ROOT "DescriptorTable(CBV(b0)), UAV(u0)"
cbuffer Constants : register(b0) {
    uint4 values[169];
};
RWByteAddressBuffer result : register(u0);

[RootSignature(ROOT)]
[numthreads(1, 1, 1)]
void CSMain() {
    result.Store4(0, values[0]);
    result.Store4(16, values[168]);
}
