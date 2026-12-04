Texture2D<float> sourceDepth : register(t260, space1);
RWTexture2D<float> destinationDepth : register(u51, space1);

[numthreads(8, 8, 1)]
void CSMain(uint3 thread : SV_DispatchThreadID) {
    uint sourceWidth, sourceHeight, destinationWidth, destinationHeight;
    sourceDepth.GetDimensions(sourceWidth, sourceHeight);
    destinationDepth.GetDimensions(destinationWidth, destinationHeight);
    if (thread.z != 0 || thread.x >= min(sourceWidth, destinationWidth) ||
        thread.y >= min(sourceHeight, destinationHeight))
        return;

    destinationDepth[thread.xy] = sourceDepth.Load(int3(thread.xy, 0));
}
