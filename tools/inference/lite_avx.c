// Optional x86-64 kernel for lite.Stage. Compile locally with
// gcc -O3 -shared -fPIC -fopenmp -mavx2 -mfma lite_avx.c -o lite_avx.so
// cl /LD /O2 /arch:AVX2 /openmp lite_avx.c
#include <immintrin.h>
#include <stdint.h>

#ifdef _MSC_VER
#include <intrin.h>
#define INLINE __forceinline
#define API __declspec(dllexport)
#else
#define INLINE inline __attribute__((always_inline))
#define API
#endif

// Reuse each 16-output BF16 tile for up to six input vectors in registers.
// Every dot product uses the same ordered FP32 FMA regardless of batch size.
static INLINE void tile(float *out, const float *in, const uint16_t *weights,
                        int depth, int width, int batch) {
    __m256 x[6], y[6];
    for (int r = 0; r < batch; ++r)
        x[r] = y[r] = _mm256_setzero_ps();
    const __m256i zero = _mm256_setzero_si256();
    for (int k = 0; k < depth; ++k) {
        // Input rows interleaved in groups of four compensate for
        // unpacklo/hi acting on the two 128-bit lanes independently.
        __m256i w = _mm256_loadu_si256((const __m256i *)(weights + k*16));
        __m256 a = _mm256_castsi256_ps(_mm256_unpacklo_epi16(zero, w));
        __m256 b = _mm256_castsi256_ps(_mm256_unpackhi_epi16(zero, w));
        for (int r = 0; r < batch; ++r) {
            __m256 v = _mm256_broadcast_ss(in + r*depth + k);
            x[r] = _mm256_fmadd_ps(a, v, x[r]);
            y[r] = _mm256_fmadd_ps(b, v, y[r]);
        }
    }
    for (int r = 0; r < batch; ++r) {
        _mm256_storeu_ps(out + width*r, x[r]);
        _mm256_storeu_ps(out + width*r + 8, y[r]);
    }
}

API int supported(void) {
#ifdef _MSC_VER
    int cpu[4];
    const int features = (1 << 12) | (1 << 27) | (1 << 28); // FMA, OSXSAVE, AVX
    __cpuid(cpu, 1);
    if ((cpu[2] & features) != features || (_xgetbv(0) & 6) != 6)
        return 0;
    __cpuidex(cpu, 7, 0);
    return (cpu[1] & (1 << 5)) != 0;
#else
    return __builtin_cpu_supports("avx2") && __builtin_cpu_supports("fma");
#endif
}

API void dense(float *out, const float *in, const uint16_t *w, int depth, int width, int n, int threads) {
    int j;
    #pragma omp parallel for num_threads(threads) schedule(static)
    for (j = 0; j < width; j += 16) {
        const uint16_t *weight = w + j*depth;
        for (int i = 0; i < n; i += 6) {
            const float *x = in + i*depth;
            float *y = out + i*width + j;
            switch (n - i) {
            case 1: tile(y, x, weight, depth, width, 1); break;
            case 2: tile(y, x, weight, depth, width, 2); break;
            case 3: tile(y, x, weight, depth, width, 3); break;
            case 4: tile(y, x, weight, depth, width, 4); break;
            case 5: tile(y, x, weight, depth, width, 5); break;
            default: tile(y, x, weight, depth, width, 6); break;
            }
        }
    }
}

// The optional draft head scans A's existing row-major BF16 input embeddings.
// Reorder the one vector for the unpack instructions instead of keeping a
// second copy of the vocabulary. This reduction only ranks proposals.
API int vocabulary_rows(float *out, const float *in, const uint16_t *table,
                        int threads, int width, int vocab) {
    float x[896];
    int i;
    if (threads < 1 || threads > 32 || vocab < 1 || !((width == 576 && vocab <= 49152)
                                                    || (width == 896 && vocab <= 151936)))
        return -1;
    for (i = 0; i < width; i += 16) {
        __m256 lo = _mm256_loadu_ps(in+i), hi = _mm256_loadu_ps(in+i+8);
        _mm256_storeu_ps(x+i, _mm256_permute2f128_ps(lo, hi, 0x20));
        _mm256_storeu_ps(x+i+8, _mm256_permute2f128_ps(lo, hi, 0x31));
    }
    #pragma omp parallel for num_threads(threads) schedule(static)
    for (i = 0; i < vocab; ++i) {
        const uint16_t *row = table + width*i;
        const __m256i zero = _mm256_setzero_si256();
        __m256 a = _mm256_setzero_ps(), b = a, c = a, d = a;
        for (int j = 0; j < width; j += 32) {
            __m256i first = _mm256_loadu_si256((const __m256i *)(row+j));
            __m256i next = _mm256_loadu_si256((const __m256i *)(row+j+16));
            a = _mm256_fmadd_ps(_mm256_loadu_ps(x+j), _mm256_castsi256_ps(_mm256_unpacklo_epi16(zero, first)), a);
            b = _mm256_fmadd_ps(_mm256_loadu_ps(x+j+8), _mm256_castsi256_ps(_mm256_unpackhi_epi16(zero, first)), b);
            c = _mm256_fmadd_ps(_mm256_loadu_ps(x+j+16), _mm256_castsi256_ps(_mm256_unpacklo_epi16(zero, next)), c);
            d = _mm256_fmadd_ps(_mm256_loadu_ps(x+j+24), _mm256_castsi256_ps(_mm256_unpackhi_epi16(zero, next)), d);
        }
        __m256 sum = _mm256_add_ps(_mm256_add_ps(a,b), _mm256_add_ps(c,d));
        __m128 half = _mm_add_ps(_mm256_castps256_ps128(sum), _mm256_extractf128_ps(sum,1));
        half = _mm_hadd_ps(half, half);
        out[i] = _mm_cvtss_f32(_mm_hadd_ps(half, half));
    }
    return 0;
}

API int vocabulary_dims(float *out, const float *in, const uint16_t *table,
                        int threads, int width, int vocab) {
    if (!((width == 576 && vocab == 49152) || (width == 896 && vocab == 151936)))
        return -1;
    return vocabulary_rows(out, in, table, threads, width, vocab);
}

API void vocabulary(float *out, const float *in, const uint16_t *table, int threads) {
    vocabulary_dims(out, in, table, threads, 576, 49152);
}
