// Fallback for title compute shaders Windows rejects: does nothing and
// binds nothing, so it fits every root signature.
[numthreads(1, 1, 1)]
void main() {}
