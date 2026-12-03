- **CPU**:    Apple M1 (8 core, 4 performance and 4 efficiency)
- **Memory**: 16 GB LPDDR4
- **Compiler**:   rustc 1.100.0 (0ef1bc386 2026-11-09)

```
ArrayPool Benchmark (1 threads, 2048 slots/thread, 16384 bytes/seg, 10s)
1s Throughput: 42.07 M allocs/s | 42.07 M deallocs/s
1s Throughput: 43.78 M allocs/s | 43.78 M deallocs/s
1s Throughput: 43.77 M allocs/s | 43.77 M deallocs/s
1s Throughput: 43.78 M allocs/s | 43.78 M deallocs/s
1s Throughput: 43.79 M allocs/s | 43.79 M deallocs/s
1s Throughput: 43.78 M allocs/s | 43.78 M deallocs/s
1s Throughput: 43.78 M allocs/s | 43.78 M deallocs/s
1s Throughput: 43.77 M allocs/s | 43.77 M deallocs/s
1s Throughput: 43.78 M allocs/s | 43.78 M deallocs/s
1s Throughput: 43.74 M allocs/s | 43.74 M deallocs/s
10s Average Throughput: 43.60 M allocs/s | 43.60 M deallocs/s
Total Operations: 438240208

ArrayPool Benchmark (2 threads, 2048 slots/thread, 16384 bytes/seg, 10s)
1s Throughput: 39.71 M allocs/s | 39.71 M deallocs/s
1s Throughput: 40.35 M allocs/s | 40.35 M deallocs/s
1s Throughput: 40.38 M allocs/s | 40.38 M deallocs/s
1s Throughput: 40.87 M allocs/s | 40.87 M deallocs/s
1s Throughput: 40.64 M allocs/s | 40.64 M deallocs/s
1s Throughput: 40.74 M allocs/s | 40.74 M deallocs/s
1s Throughput: 40.79 M allocs/s | 40.79 M deallocs/s
1s Throughput: 40.69 M allocs/s | 40.69 M deallocs/s
1s Throughput: 40.85 M allocs/s | 40.85 M deallocs/s
1s Throughput: 40.49 M allocs/s | 40.49 M deallocs/s
10s Average Throughput: 40.55 M allocs/s | 40.55 M deallocs/s
Total Operations: 405862347

ArrayPool Benchmark (4 threads, 2048 slots/thread, 16384 bytes/seg, 10s)
1s Throughput: 38.31 M allocs/s | 38.31 M deallocs/s
1s Throughput: 39.26 M allocs/s | 39.26 M deallocs/s
1s Throughput: 39.59 M allocs/s | 39.59 M deallocs/s
1s Throughput: 39.58 M allocs/s | 39.58 M deallocs/s
1s Throughput: 39.71 M allocs/s | 39.71 M deallocs/s
1s Throughput: 39.68 M allocs/s | 39.68 M deallocs/s
1s Throughput: 39.64 M allocs/s | 39.64 M deallocs/s
1s Throughput: 39.63 M allocs/s | 39.63 M deallocs/s
1s Throughput: 39.69 M allocs/s | 39.69 M deallocs/s
1s Throughput: 39.62 M allocs/s | 39.62 M deallocs/s
10s Average Throughput: 39.47 M allocs/s | 39.47 M deallocs/s
Total Operations: 395438884

ArrayPool Benchmark (8 threads, 2048 slots/thread, 16384 bytes/seg, 10s)
1s Throughput: 37.30 M allocs/s | 37.30 M deallocs/s
1s Throughput: 38.49 M allocs/s | 38.49 M deallocs/s
1s Throughput: 38.34 M allocs/s | 38.34 M deallocs/s
1s Throughput: 38.69 M allocs/s | 38.69 M deallocs/s
1s Throughput: 38.79 M allocs/s | 38.79 M deallocs/s
1s Throughput: 38.46 M allocs/s | 38.46 M deallocs/s
1s Throughput: 38.62 M allocs/s | 38.62 M deallocs/s
1s Throughput: 38.49 M allocs/s | 38.49 M deallocs/s
1s Throughput: 38.26 M allocs/s | 38.26 M deallocs/s
1s Throughput: 38.61 M allocs/s | 38.61 M deallocs/s
10s Average Throughput: 38.40 M allocs/s | 38.40 M deallocs/s
Total Operations: 384549196

ArrayPool Benchmark (16 threads, 2048 slots/thread, 16384 bytes/seg, 10s)
1s Throughput: 35.58 M allocs/s | 35.58 M deallocs/s
1s Throughput: 36.97 M allocs/s | 36.97 M deallocs/s
1s Throughput: 37.04 M allocs/s | 37.04 M deallocs/s
1s Throughput: 36.92 M allocs/s | 36.92 M deallocs/s
1s Throughput: 37.06 M allocs/s | 37.06 M deallocs/s
1s Throughput: 36.99 M allocs/s | 36.99 M deallocs/s
1s Throughput: 37.05 M allocs/s | 37.05 M deallocs/s
1s Throughput: 36.73 M allocs/s | 36.73 M deallocs/s
1s Throughput: 37.13 M allocs/s | 37.13 M deallocs/s
1s Throughput: 37.22 M allocs/s | 37.22 M deallocs/s
10s Average Throughput: 36.86 M allocs/s | 36.86 M deallocs/s
Total Operations: 369025079

ArrayPool Benchmark (32 threads, 2048 slots/thread, 16384 bytes/seg, 10s)
1s Throughput: 34.48 M allocs/s | 34.48 M deallocs/s
1s Throughput: 34.66 M allocs/s | 34.66 M deallocs/s
1s Throughput: 34.65 M allocs/s | 34.65 M deallocs/s
1s Throughput: 34.47 M allocs/s | 34.47 M deallocs/s
1s Throughput: 34.55 M allocs/s | 34.55 M deallocs/s
1s Throughput: 34.40 M allocs/s | 34.40 M deallocs/s
1s Throughput: 34.77 M allocs/s | 34.77 M deallocs/s
1s Throughput: 34.80 M allocs/s | 34.80 M deallocs/s
1s Throughput: 34.80 M allocs/s | 34.80 M deallocs/s
1s Throughput: 34.68 M allocs/s | 34.68 M deallocs/s
10s Average Throughput: 34.60 M allocs/s | 34.60 M deallocs/s
Total Operations: 347560989
```