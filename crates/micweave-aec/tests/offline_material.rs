//! 用真实素材离线复跑 AEC：读 `test/*.wav`（0.2.7 导出的参考/近端原始采样），
//! 对比实际引擎与「理想时域 NLMS」的逐秒 ERLE，用来判断「没消掉」是算法问题还是素材/链路问题。
//!
//! 素材不存在时直接跳过（CI 上没有这些文件），因此不影响常规回归。
//! 跑法：`cargo test -p micweave-aec --release --test offline_material -- --nocapture`

use micweave_aec::{AecEngine, PfdaAec, PfdaConfig, UpdateLaw};

const HOP: usize = 256;

fn read_wav(path: &std::path::Path) -> Option<(u32, Vec<f32>)> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" {
        return None;
    }
    let channels = u16::from_le_bytes([bytes[22], bytes[23]]);
    let rate = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]);
    let bits = u16::from_le_bytes([bytes[34], bytes[35]]);
    if channels != 1 || bits != 16 {
        return None;
    }
    let mut i = 12;
    while i + 8 <= bytes.len() {
        let id = &bytes[i..i + 4];
        let len =
            u32::from_le_bytes([bytes[i + 4], bytes[i + 5], bytes[i + 6], bytes[i + 7]]) as usize;
        if id == b"data" {
            let end = (i + 8 + len).min(bytes.len());
            let data = bytes[i + 8..end]
                .chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0)
                .collect();
            return Some((rate, data));
        }
        i += 8 + len + (len & 1);
    }
    None
}

/// 找到 test 目录里最新的一对 ref/mic（按文件时间戳）。
fn latest_pair() -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()?
        .parent()?
        .join("test");
    let mut refs: Vec<_> = std::fs::read_dir(&root)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            name.starts_with("micweave-aec-") && name.ends_with("-ref.wav")
        })
        .collect();
    refs.sort();
    let reference = refs.pop()?;
    let mic = std::path::PathBuf::from(reference.to_string_lossy().replace("-ref.wav", "-mic.wav"));
    Some((reference, mic))
}

fn rms(x: &[f32]) -> f64 {
    if x.is_empty() {
        return 0.0;
    }
    (x.iter().map(|v| (*v as f64) * (*v as f64)).sum::<f64>() / x.len() as f64).sqrt()
}

fn db(v: f64) -> f64 {
    20.0 * v.max(1e-12).log10()
}

/// 逐秒 ERLE（dB）：10log10(Σmic² / Σout²)。
fn erle_by_second(mic: &[f32], out: &[f32], rate: usize) -> Vec<f64> {
    let mut rows = Vec::new();
    for s in 0..(mic.len() / rate).min(60) {
        let a = &mic[s * rate..(s + 1) * rate];
        let b = &out[s * rate..(s + 1) * rate];
        let em: f64 = a.iter().map(|v| (*v as f64) * (*v as f64)).sum();
        let eo: f64 = b.iter().map(|v| (*v as f64) * (*v as f64)).sum();
        rows.push(10.0 * (em.max(1e-30) / eo.max(1e-30)).log10());
    }
    rows
}

/// 理想时域 NLMS（taps 个抽头，纯线性上界；不涉及频域近似与残余抑制）。
fn nlms_echo_cancel(
    mic: &[f32],
    far: &[f32],
    lag: usize,
    taps: usize,
    mu: f64,
    stable: bool,
) -> Vec<f32> {
    let mut w = vec![0.0f64; taps];
    let mut x = vec![0.0f64; taps];
    let mut out = vec![0.0f32; mic.len()];
    let mut power = 1e-6f64;
    let mut win_energy = 1e-9f64;
    for n in 0..mic.len() {
        // 回声到达麦克风时刻 n，对应参考的第 n - lag 个样本
        let sample = if n >= lag { far[n - lag] as f64 } else { 0.0 };
        // 移位寄存器：进一个、出一个，窗口能量增量维护。
        let dropped = x[taps - 1];
        x.copy_within(0..taps - 1, 1);
        x[0] = sample;
        win_energy = (win_energy + sample * sample - dropped * dropped).max(0.0);
        power = 0.9995 * power + 0.0005 * sample * sample;
        let mut y = 0.0f64;
        for (wi, xi) in w.iter().zip(x.iter()) {
            y += wi * xi;
        }
        let e = mic[n] as f64 - y;
        // 两种归一化：
        //  * `stable`：除以**瞬时窗口能量** Σx²（标准 NLMS，μ∈(0,2) 稳定）——这是合法的线性上界参照；
        //  * 否则：除以平滑平均功率（等效步长 ×L ≈ 1075），属过驱，在「混响 + 非线性」用例上直接发散。
        let scale = if stable {
            mu / (win_energy + 1e-9)
        } else {
            mu / (power + 1e-9)
        };
        for (wi, xi) in w.iter_mut().zip(x.iter()) {
            *wi += scale * e * xi;
        }
        out[n] = e as f32;
    }
    out
}

/// 原地基 2 FFT（自实现，避免依赖 crate 内部函数；N 必须是 2 的幂）。
fn fft(re: &mut [f64], im: &mut [f64], inverse: bool) {
    let n = re.len();
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let sign = if inverse { 1.0 } else { -1.0 };
    let mut len = 2;
    while len <= n {
        let ang = sign * 2.0 * std::f64::consts::PI / len as f64;
        let (wr, wi) = (ang.cos(), ang.sin());
        let mut i = 0;
        while i < n {
            let (mut cr, mut ci) = (1.0f64, 0.0f64);
            for k in 0..len / 2 {
                let (ar, ai) = (re[i + k], im[i + k]);
                let (br, bi) = (re[i + k + len / 2], im[i + k + len / 2]);
                let tr = br * cr - bi * ci;
                let ti = br * ci + bi * cr;
                re[i + k] = ar + tr;
                im[i + k] = ai + ti;
                re[i + k + len / 2] = ar - tr;
                im[i + k + len / 2] = ai - ti;
                let ncr = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = ncr;
            }
            i += len;
        }
        len <<= 1;
    }
    if inverse {
        for (r, imv) in re.iter_mut().zip(im.iter_mut()) {
            *r /= n as f64;
            *imv /= n as f64;
        }
    }
}

/// 教科书版 PBFDAF（重叠保留、B=256、N=512、逐 bin 归一化、无约束更新）。
///
/// 用途只有一个：给引擎当「同结构参照物」。如果它能在素材上做到 60 dB，而引擎只能 15 dB，
/// 那差距就在引擎实现里，而不是在「频域分块」这个结构上。
fn ref_pbfdaf(
    mic: &[f32],
    far: &[f32],
    mu: f64,
    partitions: usize,
    smooth: f64,
    constrained: bool,
) -> Vec<f32> {
    const BLK: usize = HOP;
    let n = 2 * BLK;
    let bins = n / 2 + 1;
    let mut h_re = vec![0.0f64; partitions * bins];
    let mut h_im = vec![0.0f64; partitions * bins];
    let mut x_re = vec![0.0f64; partitions * bins];
    let mut x_im = vec![0.0f64; partitions * bins];
    let mut norm = vec![0.0f64; bins];
    let mut frame = vec![0.0f64; n];
    let mut prev_far = vec![0.0f32; BLK];
    let mut head = 0usize;
    let mut out = vec![0.0f32; mic.len()];
    let mut acc_re = vec![0.0f64; n];
    let mut acc_im = vec![0.0f64; n];
    let mut e_re = vec![0.0f64; n];
    let mut e_im = vec![0.0f64; n];
    for blk in 0..mic.len() / BLK {
        let a = blk * BLK;
        // 1) [上一块, 当前块] 入谱历史
        for i in 0..BLK {
            frame[i] = prev_far[i] as f64;
            frame[BLK + i] = far[a + i] as f64;
        }
        prev_far.copy_from_slice(&far[a..a + BLK]);
        let mut xr = frame.clone();
        let mut xi = vec![0.0f64; n];
        fft(&mut xr, &mut xi, false);
        for k in 0..bins {
            x_re[head * bins + k] = xr[k];
            x_im[head * bins + k] = xi[k];
        }
        // 2) Y = Σ H_p·X_p
        acc_re.fill(0.0);
        acc_im.fill(0.0);
        let mut power = vec![0.0f64; bins];
        for p in 0..partitions {
            let idx = (head + partitions - p) % partitions;
            for k in 0..bins {
                let (xr, xi) = (x_re[idx * bins + k], x_im[idx * bins + k]);
                let (hr, hi) = (h_re[p * bins + k], h_im[p * bins + k]);
                acc_re[k] += hr * xr - hi * xi;
                acc_im[k] += hr * xi + hi * xr;
                power[k] += xr * xr + xi * xi;
            }
        }
        // 3) 取有效半窗
        let mut yr = acc_re.clone();
        let mut yi = acc_im.clone();
        fft(&mut yr, &mut yi, true);
        // 4) 误差（有效半窗，前半置零）
        e_re.fill(0.0);
        e_im.fill(0.0);
        for i in 0..BLK {
            let e = mic[a + i] as f64 - yr[BLK + i];
            out[a + i] = e as f32;
            e_re[BLK + i] = e;
        }
        fft(&mut e_re, &mut e_im, false);
        // 5) 逐 bin 归一化 + 更新
        for k in 0..bins {
            norm[k] = smooth * norm[k] + (1.0 - smooth) * power[k];
        }
        for p in 0..partitions {
            let idx = (head + partitions - p) % partitions;
            for k in 0..bins {
                let (xr, xi) = (x_re[idx * bins + k], x_im[idx * bins + k]);
                let gr = xr * e_re[k] + xi * e_im[k];
                let gi = xr * e_im[k] - xi * e_re[k];
                let s = mu / (norm[k] + 1e-3);
                h_re[p * bins + k] += s * gr;
                h_im[p * bins + k] += s * gi;
            }
            if constrained {
                // 把该分区的滤波器也约束回「前 BLOCK 个样本」的线性 FIR 上：
                // 不约束的话 H 会漂到循环卷积子空间，残差永远差最后那段。
                let mut tr = vec![0.0f64; n];
                let mut ti = vec![0.0f64; n];
                for k in 0..bins {
                    tr[k] = h_re[p * bins + k];
                    ti[k] = h_im[p * bins + k];
                }
                for k in 1..bins - 1 {
                    tr[n - k] = h_re[p * bins + k];
                    ti[n - k] = -h_im[p * bins + k];
                }
                fft(&mut tr, &mut ti, true);
                for v in tr.iter_mut().skip(BLK) {
                    *v = 0.0;
                }
                ti.fill(0.0);
                fft(&mut tr, &mut ti, false);
                for k in 0..bins {
                    h_re[p * bins + k] = tr[k];
                    h_im[p * bins + k] = ti[k];
                }
            }
        }
        head = (head + 1) % partitions;
    }
    out
}

#[test]
#[ignore = "离线诊断：需要 test/ 目录里导出的 -ref.wav/-mic.wav，用 --ignored 手动跑"]
fn offline_material_rerun() {
    let Some((ref_path, mic_path)) = latest_pair() else {
        eprintln!("skip: no test/*-ref.wav material");
        return;
    };
    let (rate, reference) = read_wav(&ref_path).expect("read reference wav");
    let (mic_rate, mic) = read_wav(&mic_path).expect("read mic wav");
    assert_eq!(rate, mic_rate, "sample rate mismatch between ref and mic");
    let n = reference.len().min(mic.len());
    println!(
        "\n素材：{} / {}  {} Hz  {:.2} s  ref {:.1} dBFS  mic {:.1} dBFS",
        ref_path.file_name().unwrap().to_string_lossy(),
        mic_path.file_name().unwrap().to_string_lossy(),
        rate,
        n as f64 / rate as f64,
        db(rms(&reference[..n])),
        db(rms(&mic[..n]))
    );

    // 1) 参考与近端互相关：真实回声延迟
    let probe = 4 * rate as usize;
    let start = 3 * rate as usize;
    let mut best = (0usize, f64::MIN);
    for lag in 0..(rate as usize / 2) {
        let mut num = 0.0f64;
        let mut d1 = 0.0f64;
        let mut d2 = 0.0f64;
        for k in 0..probe {
            let m = start + k;
            if m >= n || m < lag {
                continue;
            }
            let a = mic[m] as f64;
            let b = reference[m - lag] as f64;
            num += a * b;
            d1 += a * a;
            d2 += b * b;
        }
        let c = num / (d1.sqrt() * d2.sqrt()).max(1e-12);
        if c > best.1 {
            best = (lag, c);
        }
    }
    println!(
        "互相关峰：lag={} ({:.1} ms) r={:.3}",
        best.0,
        best.0 as f64 * 1000.0 / rate as f64,
        best.1
    );

    // 0) 噪声底与「理论最大 ERLE」。
    //
    //    完美线性抵消之后，输出里只剩麦克风噪声底（以及近端/环境声），所以
    //    **理论上限 = 回声电平 − 噪声底**。用 50 ms 块功率的最低 5% 估噪声底，
    //    最响 20% 估回声段电平；两者之差就是任何线性滤波器都不可能越过的天花板。
    let blk = (rate as usize / 20).max(1);
    let blocks: Vec<f64> = mic[..n]
        .chunks_exact(blk)
        .map(|c| c.iter().map(|v| (*v as f64) * (*v as f64)).sum::<f64>() / c.len() as f64)
        .collect();
    let total_power = micweave_core::signal::power_db(&mic[..n]) as f64;
    let mut sorted = blocks.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let quiet_n = (sorted.len() / 20).max(1);
    let noise_power = sorted[..quiet_n].iter().sum::<f64>() / quiet_n as f64;
    let loud_n = (sorted.len() / 5).max(1);
    let loud_power = sorted[sorted.len() - loud_n..].iter().sum::<f64>() / loud_n as f64;
    let echo_power = (10f64.powf(total_power / 10.0) - noise_power).max(1e-20);
    let bound_total = 10.0 * (echo_power / noise_power).log10();
    let bound_loud = 10.0 * (loud_power / noise_power).log10();
    let quiet_blocks = blocks.iter().filter(|p| **p < noise_power * 4.0).count() as f64;
    println!(
        "\n噪声底（最安静 5% 的 50 ms 块）{:.1} dBFS · 最响 20% {:.1} dBFS · 整段 {:.1} dBFS · 回声传输增益 {:.1} dB",
        db(noise_power.sqrt()),
        db(loud_power.sqrt()),
        total_power,
        total_power - micweave_core::signal::power_db(&reference[..n]) as f64
    );
    println!(
        "回声 − 噪声底：整段口径 {bound_total:.1} dB · 最响段口径 {bound_loud:.1} dB → \
         **理论最大 ERLE ≈ {bound_total:.1}～{bound_loud:.1} dB**"
    );
    println!(
        "低于「噪声底 +6 dB」的块占比 {:.0}%（越高说明回声空隙越多、噪声底越可信）",
        quiet_blocks / blocks.len() as f64 * 100.0
    );

    // 2) 实际引擎（与线上同一套参数：12 × 16 ms，mu 0.1 + 分区块比例步长）
    let mut engine = PfdaAec::new(PfdaConfig::default()).expect("engine");
    let mut out_engine = vec![0.0f32; n];
    for chunk in 0..(n / HOP) {
        let a = chunk * HOP;
        let mic_hop = &mic[a..a + HOP];
        let far_hop = &reference[a..a + HOP];
        engine
            .process_into(mic_hop, far_hop, &mut out_engine[a..a + HOP])
            .expect("process");
    }
    let diag = engine.diagnostics().expect("diagnostics");
    println!(
        "引擎：延迟估计 {:.1} ms · 置信度 {:.2} / 互相关 {:.2} · 采信 {}/{} 次（改写 {} 次）· 相干度 {:.2}",
        diag.estimated_delay_ms,
        diag.delay_confidence,
        diag.delay_correlation,
        diag.delay_accepts,
        diag.delay_searches,
        diag.delay_updates,
        diag.coherence
    );

    // 3) 理想 NLMS 上界（**已知延迟 2909 样本**，3072 抽头 = 192 ms）。
    //    这是「证伪延迟估计误差」的对照：延迟给定为真值，不再依赖自动估计。
    //    stable=true 是合法上界（瞬时窗口能量归一化）；stable=false 是过驱版本（会发散，仅作对照）。
    let known_lag = 2909usize;
    let nlms = nlms_echo_cancel(&mic[..n], &reference[..n], known_lag, 3072, 0.35, false);
    let nlms_stable = nlms_echo_cancel(&mic[..n], &reference[..n], known_lag, 3072, 1.0, true);
    let nlms_stable_half = nlms_echo_cancel(&mic[..n], &reference[..n], known_lag, 3072, 0.5, true);

    let sec = rate as usize;
    let e_engine = erle_by_second(&mic[..n], &out_engine[..n], sec);
    let e_nlms = erle_by_second(&mic[..n], &nlms[..n], sec);
    let e_stable = erle_by_second(&mic[..n], &nlms_stable[..n], sec);
    let e_stable_half = erle_by_second(&mic[..n], &nlms_stable_half[..n], sec);
    println!("\nsec\t引擎ERLE\t稳定NLMS(μ1.0)\t稳定NLMS(μ0.5)\t过驱NLMS");
    for (i, a) in e_engine.iter().enumerate() {
        println!(
            "{i}\t{a:.1} dB\t\t{:.1} dB\t\t{:.1} dB\t\t{:.1} dB",
            e_stable[i], e_stable_half[i], e_nlms[i]
        );
    }
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
    let last = |v: &[f64]| v.last().copied().unwrap_or(0.0);
    println!(
        "均值：引擎 {:.1} · 稳定NLMS(μ1.0) {:.1} · 稳定NLMS(μ0.5) {:.1} · 过驱NLMS {:.1} dB",
        mean(&e_engine),
        mean(&e_stable),
        mean(&e_stable_half),
        mean(&e_nlms)
    );
    println!(
        "末秒：引擎 {:.1} · 稳定NLMS(μ1.0) {:.1} · 稳定NLMS(μ0.5) {:.1} dB",
        last(&e_engine),
        last(&e_stable),
        last(&e_stable_half)
    );
    println!(
        "已达占比（末秒 ÷ 理论上限 {bound_total:.1} dB）：引擎 {:.0}% · 稳定NLMS {:.0}%",
        last(&e_engine) / bound_total * 100.0,
        last(&e_stable) / bound_total * 100.0
    );

    // 4) 参数扫描：定位到底是步长/归一化还是残余抑制限制了消回量。
    //    全部关掉残余抑制，看的才是「线性滤波器自己」消掉多少。
    println!("\n== 参数扫描（同一素材，残余抑制关闭，只看线性消回）==");
    let mut scan: Vec<(String, PfdaConfig)> = Vec::new();
    scan.push(("频域-默认(P12,mu0.1)".to_string(), PfdaConfig::default()));
    // 时域核 + 不同抽头数：抽头越短，跟踪时变（漂移）越快，但覆盖的尾巴越短。
    for p in [1usize, 2, 4, 12] {
        for mu in [0.5f32, 1.0] {
            scan.push((
                format!("时域 P{p}({p}×256) mu={mu}"),
                PfdaConfig {
                    partitions: p,
                    mu,
                    law: UpdateLaw::TimeDomain,
                    ..PfdaConfig::default()
                },
            ));
        }
    }
    for (tag, mut cfg) in scan {
        cfg.delay_min_confidence = 0.3;
        let t0 = std::time::Instant::now();
        let mut engine = PfdaAec::new(cfg).expect("engine");
        let mut out = vec![0.0f32; n];
        for chunk in 0..(n / HOP) {
            let a = chunk * HOP;
            engine
                .process_into(
                    &mic[a..a + HOP],
                    &reference[a..a + HOP],
                    &mut out[a..a + HOP],
                )
                .expect("process");
        }
        let per_hop_ms = t0.elapsed().as_secs_f64() * 1000.0 / (n / HOP) as f64;
        let per = erle_by_second(&mic[..n], &out[..n], sec);
        let curve: Vec<String> = per.iter().map(|v| format!("{v:.1}")).collect();
        let d = engine.diagnostics().expect("diag");
        println!(
            "{tag} 末秒 {:.1} dB · 线性 {:.1} dB · 上限 {:.1} dB（已达 {:.0}%）· {per_hop_ms:.3} ms/hop · 曲线 {}",
            per.last().copied().unwrap_or(0.0),
            d.erle_filter_db,
            d.headroom_db,
            d.headroom_achieved * 100.0,
            curve.join("/")
        );
    }
    for (tag, mut cfg) in [
        (
            "时域-mu0.35",
            PfdaConfig {
                mu: 0.35,
                law: UpdateLaw::TimeDomain,
                ..PfdaConfig::default()
            },
        ),
        (
            "时域-mu1.0",
            PfdaConfig {
                mu: 1.0,
                law: UpdateLaw::TimeDomain,
                ..PfdaConfig::default()
            },
        ),
    ] {
        cfg.delay_min_confidence = 0.3;
        let mut engine = PfdaAec::new(cfg).expect("engine");
        let mut out = vec![0.0f32; n];
        for chunk in 0..(n / HOP) {
            let a = chunk * HOP;
            engine
                .process_into(
                    &mic[a..a + HOP],
                    &reference[a..a + HOP],
                    &mut out[a..a + HOP],
                )
                .expect("process");
        }
        let per = erle_by_second(&mic[..n], &out[..n], sec);
        let d = engine.diagnostics().expect("diag");
        println!(
            "{tag:<14} 均值 {:.1} dB · 末秒 {:.1} dB · 线性 {:.1} dB · 延迟 {:.1} ms · 采信 {}/{} 改写 {} · 互相关 {:.2}",
            mean(&per),
            per.last().copied().unwrap_or(0.0),
            d.erle_filter_db,
            d.estimated_delay_ms,
            d.delay_accepts,
            d.delay_searches,
            d.delay_updates,
            d.delay_correlation
        );
    }

    // 5) 关键对照：把素材**预先对齐**（ref 前移真实延迟），让引擎在 delay=0 下工作。
    //    若这里能收敛、上面不能，问题就在延迟接入路径；两边都收敛不了则是核心自适应缺陷。
    let mut aligned_far = vec![0.0f32; n];
    aligned_far[best.0..].copy_from_slice(&reference[..n - best.0]);
    for (tag, mut cfg) in [("预对齐-默认", PfdaConfig::default())] {
        cfg.max_delay_ms = 0.0; // 关掉自动估计：延迟已知为 0
        cfg.delay_min_confidence = 0.0;
        let mut engine = PfdaAec::new(cfg).expect("engine");
        let mut out = vec![0.0f32; n];
        for chunk in 0..(n / HOP) {
            let a = chunk * HOP;
            engine
                .process_into(
                    &mic[a..a + HOP],
                    &aligned_far[a..a + HOP],
                    &mut out[a..a + HOP],
                )
                .expect("process");
        }
        let per = erle_by_second(&mic[..n], &out[..n], sec);
        let d = engine.diagnostics().expect("diag");
        println!(
            "{tag:<14} 均值 {:.1} dB · 末秒 {:.1} dB · 线性 {:.1} dB",
            mean(&per),
            per.last().copied().unwrap_or(0.0),
            d.erle_filter_db
        );
        println!("  逐秒：{per:?}");
    }

    // 6) 核心自适应能力自检：合成「纯线性短回声」，看引擎能不能收敛到 30 dB 以上。
    //    这一项与素材无关，用来区分「素材太刁钻」与「算法本身不收敛」。
    for (tag, mu) in [
        ("合成-mu0.9", 0.9f32),
        ("合成-mu0.35", 0.35),
        ("合成-mu0.1", 0.1),
        ("合成-mu0.05", 0.05),
    ] {
        let reps = 6; // 60 s：看稳态能到多少
        let len = n * reps;
        // SplitMix64：短滞后自相关 < 0.02，比线性同余（r≈0.75）白得多
        let mut state = 999u64;
        let far: Vec<f32> = (0..len)
            .map(|_| {
                state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^= z >> 31;
                ((z as f64 / u64::MAX as f64) * 2.0 - 1.0) as f32 * 0.05
            })
            .collect();
        let mut synthetic_mic = vec![0.0f32; len];
        for i in 0..len {
            synthetic_mic[i] = 0.9 * far[i.saturating_sub(3)] + 0.4 * far[i.saturating_sub(11)];
        }
        let cfg = PfdaConfig {
            max_delay_ms: 0.0,
            delay_min_confidence: 0.0,
            residual_suppression: 0.0,
            mu,
            ..PfdaConfig::default()
        };
        let mut engine = PfdaAec::new(cfg).expect("engine");
        let mut out = vec![0.0f32; len];
        for chunk in 0..(len / HOP) {
            let a = chunk * HOP;
            engine
                .process_into(
                    &synthetic_mic[a..a + HOP],
                    &far[a..a + HOP],
                    &mut out[a..a + HOP],
                )
                .expect("process");
        }
        let per = erle_by_second(&synthetic_mic[..len], &out[..len], sec);
        let pick: Vec<String> = per
            .iter()
            .enumerate()
            .step_by(10)
            .map(|(i, v)| format!("{i}s={v:.1}"))
            .collect();
        println!(
            "{tag}（0.9@3+0.4@11）：末秒 {:.1} dB · {}",
            per.last().copied().unwrap_or(0.0),
            pick.join(" ")
        );
    }

    // 7) 结构对照：教科书 PBFDAF（同 B/P/逐 bin 归一化，实现在本文件里，无残余抑制）。
    //    它和引擎的差就是「引擎实现问题」；它也上不去，就说明瓶颈在结构/信号本身。
    println!("\n== 教科书 PBFDAF 参照（同一素材，延迟先用真实 lag 硬对齐）==");
    let aligned_ref: Vec<f32> = {
        let mut v = vec![0.0f32; n];
        v[best.0..].copy_from_slice(&reference[..n - best.0]);
        v
    };
    for mu in [0.1f64, 0.3, 0.5] {
        for constrained in [false, true] {
            let t0 = std::time::Instant::now();
            let ref_out = ref_pbfdaf(&mic[..n], &aligned_ref, mu, 12, 0.85, constrained);
            let per = erle_by_second(&mic[..n], &ref_out, sec);
            let curve: Vec<String> = per.iter().map(|v| format!("{v:.1}")).collect();
            println!(
                "参照 mu={mu:<4} 约束={:<5} 末秒 {:.1} dB · 用时 {:?} · 曲线 {}",
                constrained,
                per.last().copied().unwrap_or(0.0),
                t0.elapsed(),
                curve.join("/")
            );
        }
    }

    // 7b) 同一套参照跑**白噪声**：区分「结构上限」与「语音非平稳导致的偏差」。
    {
        let mut state = 4242u64;
        let far: Vec<f32> = (0..n)
            .map(|_| {
                state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^= z >> 31;
                ((z as f64 / u64::MAX as f64) * 2.0 - 1.0) as f32 * 0.05
            })
            .collect();
        let mut mic = vec![0.0f32; n];
        for i in 0..n {
            mic[i] = 0.9 * far[i.saturating_sub(3)] + 0.4 * far[i.saturating_sub(11)];
        }
        for mu in [0.1f64, 0.3, 0.5] {
            let out = ref_pbfdaf(&mic, &far, mu, 12, 0.85, false);
            let per = erle_by_second(&mic, &out, sec);
            let curve: Vec<String> = per.iter().map(|v| format!("{v:.1}")).collect();
            println!(
                "参照-白噪声 mu={mu:<4} 末秒 {:.1} dB · 曲线 {}",
                per.last().copied().unwrap_or(0.0),
                curve.join("/")
            );
        }
    }

    // 7c) 把素材重复 3 遍（30 s）跑参照：判断 10 s 内的低消回是「收敛慢」还是「天花板」。
    {
        let reps = 6;
        let mut long_mic = Vec::with_capacity(n * reps);
        let mut long_ref = Vec::with_capacity(n * reps);
        for _ in 0..reps {
            long_mic.extend_from_slice(&mic[..n]);
            long_ref.extend_from_slice(&aligned_ref[..n]);
        }
        for (cfg, tag) in [
            (PfdaConfig::default(), "频域60s-mu0.1"),
            (
                PfdaConfig {
                    mu: 1.0,
                    law: UpdateLaw::TimeDomain,
                    ..PfdaConfig::default()
                },
                "时域60s-mu1.0",
            ),
            (
                PfdaConfig {
                    mu: 0.1,
                    law: UpdateLaw::TimeDomain,
                    ..PfdaConfig::default()
                },
                "时域60s-mu0.1",
            ),
        ] {
            let mut cfg = cfg;
            cfg.max_delay_ms = 0.0;
            cfg.delay_min_confidence = 0.0;
            cfg.residual_suppression = 0.0;
            let mut engine = PfdaAec::new(cfg).expect("engine");
            let mut out = vec![0.0f32; long_mic.len()];
            for chunk in 0..(long_mic.len() / HOP) {
                let a = chunk * HOP;
                engine
                    .process_into(
                        &long_mic[a..a + HOP],
                        &long_ref[a..a + HOP],
                        &mut out[a..a + HOP],
                    )
                    .expect("process");
            }
            let per = erle_by_second(&long_mic, &out, sec);
            let pick: Vec<String> = per
                .iter()
                .enumerate()
                .step_by(3)
                .map(|(i, v)| format!("{i}s={v:.1}"))
                .collect();
            println!(
                "{tag} 末秒 {:.1} dB · {}",
                per.last().copied().unwrap_or(0.0),
                pick.join(" ")
            );
        }
        for mu in [0.3f64, 0.5] {
            let out = ref_pbfdaf(&long_mic, &long_ref, mu, 12, 0.85, false);
            let per = erle_by_second(&long_mic, &out, sec);
            let pick: Vec<String> = per
                .iter()
                .enumerate()
                .step_by(3)
                .map(|(i, v)| format!("{i}s={v:.1}"))
                .collect();
            println!(
                "参照30s mu={mu:<4} 末秒 {:.1} dB · {}",
                per.last().copied().unwrap_or(0.0),
                pick.join(" ")
            );
        }
    }
}
