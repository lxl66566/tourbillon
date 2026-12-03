# tourbillon

[English](./README.md) | 简体中文

带持久化缓存和交替 A/B 对比的 Rust benchmark 工具。

## 特色

- **交替执行 A/B 对比。** 两种形态：`cargo bench -- --compare latest` 对比同一 bench 的两个构建；`tourbillon::ab_pair` 在同一进程内对比同一负载的两种实现。测量交替执行，抵消机器波动，用更少的执行次数达到目标精度。（思路借鉴自 [tango](https://github.com/bazhenov/tango)）
- **减少布局偏差。** 代码在内存中的布局会影响执行时间（Memory Layout Lottery）。检测到性能变化时，tourbillon 自动在新进程中复测；进程内 A/B 则会把每段代码编译成多个不同地址的副本轮流测量。复现不出的结论降级为 `inconclusive`，不作为确定结果报告。
- **自适应停止采样。** 先探测并确定每批的迭代次数，再按批采样，直到 95% 置信区间达到目标精度（默认 ±2%）。波动较大的测试持续采样至 `--max-time` 上限（默认 10 秒），仍不收敛则如实标注 `imprecise`。采样默认带 16 个样本的下限，多峰负载难以只凭单一稳定模式的过窄置信区间提前停止；`--min-samples N` 可上调，`--min-samples 0` 关闭，单个基准可用 `#[bench(min_samples = N)]` 上调。
- **二进制指纹缓存，避免复测。** 测试结果按编译后的二进制文件 hash 和测量参数持久化保存。代码没改时，再跑 `cargo bench` 直接从缓存读取，不再重测。bench 中途打断也能断点续测；不需要手动管理 baseline。
- **接入简单，输出克制。** 可用 `#[tourbillon::bench]` 注册测试，支持直接测源码里的 private 函数。输出只有终端表格或单个 JSON 文件，不生成 HTML、图表或 CSV。

## 快速开始

用 `cargo add tourbillon --dev` 添加依赖，并关闭 bench 目标的默认测试框架：

```toml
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

第一个闭包是 candidate，第二个是 baseline；报告会输出独立的 A/B 表格，带交替执行的比率和 verdict，pair 回归时同样以退出码 1 阻断 `cargo bench`。与 setup 形式同理，按主体需要什么来选：只读负载用 `ab_pair`，原地修改输入的负载用 `ab_pair_mut`，跨迭代持有可变状态（复用的解码器和输出缓冲）的负载用 `ab_pair_state`——每个 arm 是一个按 draw 调用的工厂，每次测量都重建新状态，共享输入仍是同一份字节；`.with_arm_names("zstdx", "libzstd")` 可在实现名比 candidate/baseline 更可读时重命名 arm id。`--no-ab` 跳过一次运行的 pair 测量。

`regressed` 或 `improved` 的 verdict 不会只凭一次测量下结论。两段代码在内存里的落点在进程启动时一次定死，每次运行都不一样，而落点带来的快慢差轻松就有几个百分点，偶尔大得多。所以 change verdict 会在新进程里再测一遍，第二次也测到方向相同、大小相近的变化才保留；两次对不上就降级为 `inconclusive (unconfirmed)`——那个变化只是落点运气，加大预算救不回来。重测没能跑起来（比如 worker 崩溃）时保留第一次的结论，标注 `(confirm failed)`；慢的 bench 跳过重测，保留单次结论。`--confirm-draws K`（默认 1，`0` 关闭）让更严格的门禁多测几遍。

还有一部分落点效应在链接时就定死了，换多少个新进程都躲不开。进程内的 A/B pair 因此把每条臂编译成多个位于不同地址的副本（`--layout-copies`，默认 4，`0` 关闭，单个 pair 可用 `.layout_copies(K)` 覆盖），轮流测量。结果随副本翻转的 verdict 会降级为 `inconclusive (placement)`，副本之间对不上时表格会打印各副本的取值范围。示例套件里的 `sum_styles` 假回归就是这样退役的：两条语义相同的循环在单一固定地址对上读 +90%，开启副本后每次都是约 +0.1% 的 `unchanged`。

### 吞吐量输出

声明每次迭代的处理量后，报告会从测得的 time/iter 推导速率：终端表格多出 `throughput` 列，JSON 输出多出 `throughput` 对象。只有当至少一个 bench 声明了吞吐量时才会显示该列。

四个单位，每个 bench 只能选一个（互斥）：

| 选项            | 枚举                       | 进制                                          |
| --------------- | -------------------------- | --------------------------------------------- |
| `bytes`         | `Throughput::Bytes`        | IEC 1024（`B/s`、`KiB/s`、`MiB/s`、`GiB/s`…） |
| `bytes_decimal` | `Throughput::BytesDecimal` | SI 1000（`B/s`、`KB/s`、`MB/s`、`GB/s`…）     |
| `bits`          | `Throughput::Bits`         | SI 1000（`b/s`、`Kb/s`、`Mb/s`、`Gb/s`…）     |
| `elements`      | `Throughput::Elements`     | SI 1000（`elem/s`、`Kelem/s`、`Melem/s`…）    |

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

速率同样带着时间估计的误差：区间较宽时表格里显示成括号（如 `625 MiB/s [618.8..631.3]`），JSON 里是 `per_sec_lo`/`per_sec_hi`；区间很窄时只显示点值，`too_fast` 条目显示破折号。

克隆开销计入速率的条目（`bench_with_setup_mut`、`ab_pair_mut` 两个 arm、属性 `args` 条目）的速率包含克隆开销：克隆按设计在计时循环内执行，报告的是工作加克隆的速率。`clone N%` 注记和 `clone_share_pct` JSON 字段会给出占比，无需 profiler 就能看出被克隆主导的速率。

### 测试 `src/` 中的私有函数

`dev-dependencies` 在 `src/` 下不可见，改用可选依赖配一个 feature 即可：

```toml
[dependencies]
tourbillon = { version = "0.3", optional = true }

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

## 常用命令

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
# （--no-fail-on-regressed 保留退化结论但退出码为 0）
cargo bench -- --compare latest --json report.json --quiet
```

## 与 criterion、divan、tango 的区别

- criterion.rs：生态成熟，提供 HTML 图表和报告。采用固定的预热时间和采样次数，做版本对比需要手动命名和管理 baseline。
- divan：宏注册手感与 tourbillon 相似，但没有历史数据持久化、JSON 输出和内置 A/B 对比功能。
- tango：开创了 Rust 下交替回放二进制做 A/B 对比的做法，tourbillon 的 `--compare` 正是借鉴于此。不同的是，tourbillon 还会按二进制指纹自动缓存单次结果和历史可执行文件，改完代码直接 `--compare latest` 即可，不用手工管理旧二进制。

## 注意事项与限制

- 计时约定：函数体内的所有操作都会被计时。请用 `std::hint::black_box` 包住输入和输出，并保证测试逻辑是确定性的，否则 A/B 配对对比不成立。主体可以像普通代码一样打印和读 stdin：测量期间 stdout 被重定向到 stderr（worker 子进程同样在启动时处理），所以调试期的 `println!`/`dbg!` 不会污染比较结果，也不会破坏 `--json -` 的纯 JSON 输出；worker 里的主体读 stdin 会直接得到 EOF，而不会吃掉协议命令。
- 精度与对比：默认的 `--precision 2`（±2%）适合日常开发，跑得快。需要更稳的单次数据时可传 `--precision 1` 或 `0.5`。想检测 1% 级别的细微差异，直接用 `--compare` 比一味调高单次精度靠谱得多。
- 顺序停止下的 CI 覆盖率：采样一看到 CI 够窄就停，报告的区间因此略微偏乐观。按批检查限制了这种偏差；发布级数据请用 `--precision 1`，对比结论靠确认重测兜底。
- 本地缓存范围：历史记录保存在本机用户缓存目录，按工作区路径和二进制指纹索引。不支持跨机器对比，升级 `tourbillon` 也会使旧缓存失效。默认保留最近 8 个可执行文件；旧二进制一旦被清理，`--compare` 会回退为读取历史采样数据，并标记为低置信度。

## 文档

- CLI 用法、完整参数与技巧：[skills/tourbillon/reference/usage.md](skills/tourbillon/reference/usage.md)
- 编写基准与 A/B 对比：[skills/tourbillon/reference/writing-benches.md](skills/tourbillon/reference/writing-benches.md)
- 解读输出（表格、判定与 JSON）：[skills/tourbillon/reference/output.md](skills/tourbillon/reference/output.md)
- 测量机制与精度调优：[skills/tourbillon/reference/fine-control.md](skills/tourbillon/reference/fine-control.md)
- 示例：[tourbillon/benches/example.rs](tourbillon/benches/example.rs)
