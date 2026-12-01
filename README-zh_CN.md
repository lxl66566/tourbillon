# tourbillon

[English](./README.md) | 简体中文

带二进制级持久化缓存和交替 A/B 对比的 Rust benchmark 工具。

## 特性

- **二进制指纹缓存，避免复测。** 测试结果按编译后的二进制文件 hash 和测量参数持久化保存。代码没改时，再跑 `cargo bench` 直接从缓存读取，不再重测。bench 中途打断也能断点续测；不需要手动管理 baseline。
- **交替执行 A/B 对比。** bench 按对交替运行：既可用 `cargo bench -- --compare latest` 对比新旧两个 build，也可用 `tourbillon::ab_pair` 在同一进程内对比同一负载的两个实现。波动同时落到两边，相互抵消。（思路借鉴自 [tango](https://github.com/bazhenov/tango)）
- **自适应停止采样。** 先用短探针确定每次批处理的迭代次数，再按批采样，直到 95% 置信区间达到目标精度（默认 ±2%）。波动较大的测试会持续采样至 `--max-time` 上限（默认 10 秒）；仍然不收敛会如实标为 `imprecise`。
- **接入简单，输出克制。** 可用 `#[tourbillon::bench]` 注册测试，支持直接测源码里的 private 函数。输出只有终端表格或单个 JSON 文件，不生成 HTML、图表或 CSV。

## 快速开始

在 `Cargo.toml` 中添加依赖，并关闭 bench 目标的默认测试框架：

```toml
[dev-dependencies]
tourbillon = "0.2"

[[bench]]
name = "example"
harness = false
```

编写 `benches/example.rs`：

```rust
use std::{hint::black_box, sync::LazyLock};

// 普通 benchmark：整个函数体都会计入耗时。
#[tourbillon::bench]
fn sum_u64s() {
    static DATA: LazyLock<Vec<u64>> = LazyLock::new(|| (0..8192).map(|i| i * 2 / 3).collect());
    black_box(DATA.iter().sum::<u64>());
}

// 参数化输入：注册 `takes_n/100` 和 `takes_n/10_000`。
// 每次执行会自动 clone 参数，并在边界处套上 `black_box`。
#[tourbillon::bench(args = [100, 10_000])]
fn takes_n(n: u64) {
    let mut acc = 0u64;
    for i in 0..n {
        acc = acc.wrapping_mul(31).wrapping_add(i);
    }
    black_box(acc);
}

// 泛型实例化：注册 `accumulate/u32` 和 `accumulate/u64`。
#[tourbillon::bench(types = [u32, u64])]
fn accumulate<T: Default + std::ops::Add<Output = T> + From<u8> + Copy>() {
    let mut acc = T::default();
    for i in 0..512u32 {
        acc = acc + T::from(u8::try_from(i % 256).unwrap());
    }
    black_box(acc);
}

// 分组：为模块内的测试加上 `sort/` 前缀。
#[tourbillon::bench_group(name = "sort")]
mod sort {
    #[tourbillon::bench]
    fn insertion() {
        /* ... */
    }
}

#[tourbillon::main]
fn main() {}
```

运行 `cargo bench`：

```console
> cargo bench
benchmark      │ time/iter  95% CI         │ samples
───────────────┼───────────────────────────┼────────
accumulate/u32 │     24 ns  [24..24]       │       4
sum_u64s       │    405 ns  [405..405]     │       4
takes_n/10_000 │  1.416 µs  [1.408..1.425] │       4
sort
└─ insertion   │    611 ns  [610..612]     │       4
```

## 更多示例

### 把初始化放到计时循环之外

构造开销较大的输入数据时，可以用 `bench_with_setup` 注册并传给 `main_with`。通过 `#[tourbillon::bench]` 静态注册的测试依然会一起运行。计时主体拿到的是输入的引用：计时循环内不做任何 clone，输入类型只需满足 `'static`，并且签名把“主体只读”变成编译期保证。

```rust
fn main() {
    let registry = tourbillon::RegistryBuilder::new().bench(tourbillon::bench_with_setup(
        "sort/setup_sum",
        || (0..65_536).map(u64::from).collect::<Vec<u64>>(),             // 只跑一次，不计时
        |data: &Vec<u64>| std::hint::black_box(data.iter().sum::<u64>()), // 计时的主体逻辑
    ));
    tourbillon::main_with(registry);
}
```

会原地修改输入的主体（排序、原地压缩）每次执行都需要一份新输入：请用 `bench_with_setup_mut`，主体每次拿到一份 clone —— 这个 clone 本身就是诚实测量的一部分。按输入是否可变来选择形式，不要凭巧合。

### 对比两个实现

`--compare` 配对的是同一个 bench 的两个 build。要在进程内对比同一负载的两个不同实现——同一时段执行、共享输入、波动抵消——注册一个 A/B pair：

```rust
fn main() {
    let registry = tourbillon::RegistryBuilder::new()
        // 只读负载：两个实现借用同一份共享输入，clone 开销不进入被测的
        // 比率，`Fn(&I)` 签名把“主体不得修改输入”变成编译期保证。
        .ab_pair(tourbillon::ab_pair(
            "codec/decode",
            || corpus(),                                          // 共享输入，只构建一次
            |data: &Vec<u8>| std::hint::black_box(decode_a(data)),
            |data: &Vec<u8>| std::hint::black_box(decode_b(data)),
        ))
        // 原地修改型负载：每个 arm 每次执行拿到共享输入的一份新 clone
        //（两边对称）。
        .ab_pair(tourbillon::ab_pair_mut(
            "sort/pdq_vs_heap",
            || (0..20_000).rev().collect::<Vec<u32>>(),
            |mut data: Vec<u32>| { data.sort_unstable(); std::hint::black_box(data); },
            |mut data: Vec<u32>| { heapsort(&mut data); std::hint::black_box(data); },
        ));
    tourbillon::main_with(registry);
}
```

第一个闭包是 candidate，第二个是 baseline；报告会输出独立的 A/B 表格，带交替执行的比率和 verdict，pair 回归时同样以退出码 1 阻断 `cargo bench`。与 setup 形式同理，按输入是否可变来选：只读负载用 `ab_pair`，原地修改输入的负载用 `ab_pair_mut`。

`improved`/`regressed` verdict（pair 或 `--compare` 产生的均可）会在新进程里再测一次来确认：两段代码在地址空间中的位置在进程存活期间固定不变，交替执行能抵消机器漂移，却抵消不了这个位置效应。只有第二次测量同时复现方向和幅度时才保留原 verdict；否则降级为 `inconclusive (unconfirmed)`，与采样时间上限导致的 `inconclusive (cap)` 在表格和 JSON 中都有区分：提高预算对上限有效，对未复现的测量无效。确认失败（进程启动、协议、worker 崩溃）时保留单次测量的 verdict，并输出一条 stderr 警告。这次确认的代价是多一次测量，外加每个 layout 副本两次进程创建；第一次测量耗时加上固定的启动开销超过 `--max-time` 的四分之一时跳过。两次测量的数值都会记录在 JSON 报告的 `confirmation` 字段里。`--confirm-draws K`（默认 1，`0` 关闭，最大 16）把一次确认抽成 K 次：单次存活概率为 `p` 的假 verdict 在 K 次下的存活率是 `p^K`，严格的门禁可以为此多付费；预算规则随次数同步放大，超过一次时 JSON 记录会列出每一次测量。新生成的比对 worker 还会携带一段随机长度的环境变量填充，同一轮测量的两个 worker 长度相同，保证公平：环境大小会移动初始栈及其下方所有数据，从而采样到按整页移动的 ASLR 触及不到的页内布局分量。

新进程只能重抽按整页移动的镜像基址，重抽不了两段代码在镜像内部的相对地址，所以链接期固定下来的布局分量（循环对齐、指令缓存组、分支预测器冲突）会在每一轮测量中原样复现。进程内 A/B pair 默认把每条臂复制到 K 个地址来采样这个分量（`--layout-copies`，默认 4，`0` 关闭，单个 pair 可用 `.layout_copies(K)` 覆盖）：每条臂的代码被编译成 K 份物理上不同的副本，第 `i` 对测量两条臂的第 `i % K` 份，change verdict 要求所有测到的副本方向一致、幅度在确认容差之内，否则降级为 `inconclusive (placement)`。扫描共享同一轮的 `--max-time` 上限，轻量 pair 几乎零成本；JSON 报告携带 `layout_copies`、各副本的 `copy_pcts` 及 `copy_pct_spread`，幅度超过容差时表格会显示副本区间。在示例套件上这消除了一次假回归：`sum_styles` 的两条语义相同的臂在单一固定地址对上读出 `+90%`，而开启复制后每次都读出约 `+0.1%` 的 `unchanged`。

### 吞吐量输出

声明每次迭代的处理量后，报告会从测得的 time/iter 推导速率：终端表格多出 `throughput` 列，JSON 输出多出 `throughput` 对象。只有当至少一个 bench 声明了吞吐量时才会显示该列。

四个单位，每个 bench 只能选一个（互斥）：

| 选项 | 枚举 | 进制 |
| --- | --- | --- |
| `bytes` | `Throughput::Bytes` | IEC 1024（`B/s`、`KiB/s`、`MiB/s`、`GiB/s`…） |
| `bytes_decimal` | `Throughput::BytesDecimal` | SI 1000（`B/s`、`KB/s`、`MB/s`、`GB/s`…） |
| `bits` | `Throughput::Bits` | SI 1000（`b/s`、`Kb/s`、`Mb/s`、`Gb/s`…） |
| `elements` | `Throughput::Elements` | SI 1000（`elem/s`、`Kelem/s`、`Melem/s`…） |

`bytes` 采用内存容量惯用的 IEC 记法（`bytes = 1024` 显示为 `1 KiB/s`）；磁盘与网络速率应使用 `bytes_decimal` 或 `bits`。

```rust
#[tourbillon::bench(bytes = 8192 * 8)] // 每次迭代处理 64 KiB
fn sum_u64s() {
    /* ... */
}

// `args`/`types` 的表达式可以引用参数 / 类型参数，处理量按条目逐一求值。
#[tourbillon::bench(args = [64, 1024], elements = n)]
fn takes_n(n: u64) {
    /* ... */
}

// 组级声明：作用于组内所有未自行声明的 bench；嵌套组以内层为准。
#[tourbillon::bench_group(name = "hash", bits = 4096)]
mod hash {
    /* ... */
}

// 编程式注册：在 `BenchSpec` 或 `AbPairSpec` 上链式调用 `.throughput(...)`。
let spec = tourbillon::bench_with_setup("setup_sum", setup, routine)
    .throughput(tourbillon::Throughput::Elements(65_536));
```

速率继承时间估计的不确定度：均值的 CI 单调映射为速率 CI，写入 JSON `throughput` 对象的 `per_sec_lo`/`per_sec_hi`；在表格里，只有当区间宽度有信息量时才显示括号（如 `625 MiB/s [618.8..631.3]`），较窄时只显示点值，`too_fast` 条目显示破折号。

克隆共享输入的条目（`bench_with_setup_mut`、`ab_pair_mut` 两个实现）的速率包含克隆开销：克隆按设计在计时循环内执行，报告的是工作加克隆的速率。`clone N%` 注记和 `clone_share_pct` JSON 字段会给出占比，无需 profiler 就能看出被克隆主导的速率。

### 测试 `src/` 中的私有函数

`dev-dependencies` 在 `src/` 下不可见，改用可选依赖配一个 feature 即可：

```toml
[dependencies]
tourbillon = { version = "0.2", optional = true }

[features]
bench = ["dep:tourbillon"]
```

```rust
#[cfg_attr(feature = "bench", tourbillon::bench)]
fn internal_helper() {
    /* ... */
}
```

运行 `cargo bench --features bench`。

## 常用工作流

```sh
# 代码未改动：所有测试直接从缓存读取
cargo bench

# 改完代码后，与上一次运行做交替 A/B 对比
cargo bench -- --compare latest

# 指定历史运行的指纹前缀做对比
cargo bench -- --compare 9f3a1c

# 不改代码，对比不同运行期环境变量的性能差异
cargo bench -- --compare latest --worker-env RAYON_NUM_THREADS=1

# 只跑单个测试：传入完整 id 作为子串（--list 可查看全部 id）
cargo bench -- sort/insertion

# 按子串过滤一组测试，或用 --skip 排除指定测试
cargo bench -- sort --skip insertion

# 查看已注册的全部测试 id，不执行测量
cargo bench -- --list

# 强制重新测量
cargo bench -- --no-resume
cargo bench -- --rerun sort

# 用于 CI 卡点：写入 JSON、关闭表格，任一测试退化则退出码为 1
cargo bench -- --compare latest --json report.json --quiet
```

## 与 criterion、divan、tango 的区别

- criterion.rs：生态成熟，提供 HTML 图表和报告。采用固定的预热时间和采样次数，做版本对比需要手动命名和管理 baseline。
- divan：宏注册手感与 tourbillon 相似，但没有历史数据持久化、JSON 输出和内置 A/B 对比功能。
- tango：开创了 Rust 下交替回放二进制做 A/B 对比的做法，tourbillon 的 `--compare` 正是借鉴于此。不同的是，tourbillon 还会按二进制指纹自动缓存单次结果和历史可执行文件，改完代码直接 `--compare latest` 即可，不用手工管理旧二进制。

## 测量诚实性

- 每次运行开始时会测量时钟的真实粒度（约 1 ms 开销），并记入 JSON 运行文档的 `timer_resolution_ns` 字段。测量结果用于探测阶段的计时下限、离群值裁剪的下限和 `too_fast` 判定；在时钟较粗的机器（虚拟机常见）上会自动抬高默认 `--slice`，让单个样本跨越上千个时钟刻度。用户显式传入的 `--slice` 始终原样生效。
- 在 Linux 上，每次运行开始会读取 sysfs，当 CPU 频率管理会干扰计时报出警告：非 `performance` 的 cpufreq governor、生效中的频率范围、或开启的 turbo。警告输出到 stderr，并随 `meta.json` 和 JSON 运行文档的 `environment_warnings` 字段持久化。缺失的 sysfs 路径（虚拟机、非 Intel 机器）静默跳过；其他平台为空操作。
- 在 Unix 上，每个测试前后各做一次 `getrusage` 调用（共两次），测量采样墙上时间中内核态所占的比例。达到或超过 5% 时，表格行会标注 `kernel N%`，精确比例写入 JSON 文档的 `kernel_share_pct` 字段并随结果缓存：被缺页和系统调用占据的墙上时间测的不是函数体本身。非 Unix 平台不提供该比例。
- 每个结果的 JSON estimate 除了均值与 CI，还携带样本极值：原始 `min_ns`/`max_ns`（最小值是受污染最少的单个墙上时钟读数）与 Tukey 围栏内的 `fenced_lo_ns`/`fenced_hi_ns`（pytest-benchmark 的 `ld15iqr`/`hd15iqr`：离群值围栏内最低/最高的样本）。表格只保留 time/CI，极值仅在 JSON 中输出。

## 注意事项与限制

- 计时约定：函数体内的所有操作都会被计时。请用 `std::hint::black_box` 包住输入和输出，并保证测试逻辑是确定性的，否则 A/B 配对对比不成立。
- 精度与对比：默认的 `--precision 2`（±2%）适合日常开发，跑得快。需要更稳的单次数据时可传 `--precision 1` 或 `0.5`。想检测 1% 级别的细微差异，直接用 `--compare` 比一味调高单次精度靠谱得多。
- 顺序停止下的 CI 覆盖率：采样在 CI 一旦足够窄时立即停止（每批 4 个样本检查一次），因此报告的区间以停止规则为条件。批粒度限制了偷看效应但无法消除（nanobench 对同类问题的模拟：单样本顺序停止在名义 95% 下实际覆盖 92.9%，两阶段先导加丢弃覆盖 96.0%）。发布级数据请用 `--precision 1`，对比结论依赖确认抽样；先导加丢弃模式已记录为备选方案，暂未实现。
- 本地缓存范围：历史记录保存在本机用户缓存目录，按工作区路径和二进制指纹索引。不支持跨机器对比，升级 `tourbillon` 也会使旧缓存失效。默认保留最近 8 个可执行文件；旧二进制一旦被清理，`--compare` 会回退为读取历史采样数据，并标记为低置信度。

## 文档

- 完整 CLI 参数、统计细节与使用技巧：[skills/tourbillon/reference/usage.md](skills/tourbillon/reference/usage.md)
- 示例：[tourbillon/benches/example.rs](tourbillon/benches/example.rs)
