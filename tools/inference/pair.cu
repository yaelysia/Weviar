// One warp per matrix row keeps short decode batches simple.
// The weight buffer is BF16 as stored. Accumulation, KV and the wire are FP32.
#include <cuda_runtime.h>
#include <math.h>
using W = unsigned short;
constexpr int D = 64, T = 128;
#ifdef QWEN2_05B
constexpr int H = 896, KV = 128, M = 4864, V = 151936;
constexpr float EPS = 1.e-6f, THETA = 1000000.f;
#define EMBED qwen_embed
#else
constexpr int H = 576, KV = 192, M = 1536, V = 49152;
constexpr float EPS = 1.e-5f, THETA = 100000.f;
#define EMBED embed
#endif
constexpr int HEADS = H / D, GROUP = H / KV;
static_assert((H + KV) % (2 * T) == 0, "whole rotary blocks required");
__device__ float load(W x) { return __uint_as_float(unsigned(x) << 16); }
__device__ float sum(float x) {
    for (int i = 16; i; i /= 2)
        x += __shfl_down_sync(0xffffffff, x, i);
    return x;
}
template<bool Max>
__device__ float reduce(float x) {
    __shared__ float partial[T / 32];
    int t = threadIdx.x;
    for (int i = 16; i; i /= 2) {
        float y = __shfl_down_sync(0xffffffff, x, i);
        x = Max ? fmaxf(x, y) : x + y;
    }
    if (!(t % 32)) partial[t / 32] = x;
    __syncthreads();
    x = partial[0];
    for (int i = 1; i < T / 32; ++i)
        x = Max ? fmaxf(x, partial[i]) : x + partial[i];
    __syncthreads();
    return x;
}
extern "C" __global__ void EMBED(const int *ids, const W *table, float *x) {
    int row = blockIdx.x;
    for (int j = threadIdx.x; j < H; j += T)
        x[row * H + j] = load(table[ids[row] * H + j]);
}
extern "C" __global__ void rms(const float *x, const W *weight, float *out) {
    x += blockIdx.x * H;
    out += blockIdx.x * H;
    float s = 0;
    for (int j = threadIdx.x; j < H; j += T) s += x[j] * x[j];
    float scale = rsqrtf(reduce<false>(s) / H + EPS);
    for (int j = threadIdx.x; j < H; j += T)
        out[j] = x[j] * scale * load(weight[j]);
}
__device__ float dot(const float *x, const W *w, int n) {
    float s = 0;
    for (int i = threadIdx.x % 32; i < n; i += 32) s += x[i] * load(w[i]);
    return sum(s);
}
extern "C" __global__ void qkv(const float *x, const W *qw, const W *kw, const W *vw,
#ifdef QWEN2_05B
                               const W *qb, const W *kb, const W *vb,
#endif
                               float *q, float *k, float *v, int pos) {
    int row = blockIdx.y, j = blockIdx.x * (T/32) + threadIdx.x / 32;
    int i = j < H ? j : (j-H) % KV;
    const W *weight = j < H ? qw : (j < H+KV ? kw : vw);
    float y = dot(x + row*H, weight + i*H, H);
    if (threadIdx.x % 32 == 0) {
#ifdef QWEN2_05B
        y += load((j < H ? qb : (j < H+KV ? kb : vb))[i]);
#endif
        if (j < H) q[row*H+i] = y;
        else (j < H+KV ? k : v)[(pos+row)*KV+i] = y;
    }
}
extern "C" __global__ void rotate(float *q, float *k, int pos) {
    int row = blockIdx.y, j = blockIdx.x * T + threadIdx.x;
    int head = j / (D/2), i = j % (D/2);
    float *p = head < HEADS ? q + row*H + head*D : k + (pos+row)*KV + (head-HEADS)*D;
    float c, s;
    sincosf((pos+row) * powf(THETA, -2.f*i/D), &s, &c);
    float a = p[i], b = p[i+D/2];
    p[i] = a*c - b*s;
    p[i+D/2] = b*c + a*s;
}
extern "C" __global__ void attention(const float *q, const float *k, const float *v,
                                     float *out, int pos) {
    __shared__ float weights[1024];
    int row = blockIdx.y, head = blockIdx.x, n = pos+row+1, t = threadIdx.x;
    q += row*H + head*D;
    k += (head/GROUP)*D;
    v += (head/GROUP)*D;
    float top = -INFINITY;
    for (int i = t; i < n; i += T) {
        float x = 0;
        for (int j = 0; j < D; ++j) x += q[j]*k[i*KV+j];
        weights[i] = x / 8.f;
        top = fmaxf(top, weights[i]);
    }
    top = reduce<true>(top);
    float s = 0;
    for (int i = t; i < n; i += T) {
        weights[i] = expf(weights[i] - top);
        s += weights[i];
    }
    s = reduce<false>(s);
    if (t < D) {
        float x = 0;
        for (int i = 0; i < n; ++i) x += weights[i] * v[i*KV+t];
        out[row*H + head*D + t] = x / s;
    }
}
extern "C" __global__ void project(const float *x, const W *w, float *out, int n) {
    int j = blockIdx.x * (T/32) + threadIdx.x/32;
    float y = dot(x + blockIdx.y*n, w+j*n, n);
    if (threadIdx.x % 32 == 0) out[blockIdx.y*H+j] += y;
}
extern "C" __global__ void mlp(const float *x, const W *gate, const W *up, float *out) {
    int j = blockIdx.x * (T/32) + threadIdx.x/32;
    x += blockIdx.y*H;
    float a = dot(x, gate+j*H, H);
    float b = dot(x, up+j*H, H);
    if (threadIdx.x % 32 == 0) out[blockIdx.y*M+j] = a / (1.f+expf(-a)) * b;
}
extern "C" __global__ void vocab(const float *x, const W *w, float *logits) {
    int j = blockIdx.x * (T/32) + threadIdx.x/32;
    float y = dot(x + blockIdx.y*H, w+j*H, H);
    if (threadIdx.x % 32 == 0) logits[blockIdx.y*V+j] = y;
}
extern "C" __global__ void best(const float *logits, int *ids) {
    logits += blockIdx.x*V;
    float top = -INFINITY;
    int id = 0;
    for (int i = threadIdx.x; i < V; i += T)
        if (logits[i] > top) { top = logits[i]; id = i; }
    top = reduce<true>(top);
    float index = logits[id] == top ? -float(id) : -float(V);
    int winner = -int(reduce<true>(index));
    if (!threadIdx.x) ids[blockIdx.x] = winner;
}
