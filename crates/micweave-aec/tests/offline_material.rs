//! 用真实素材离线复跑 AEC：读 `test/*.wav`（0.2.7 导出的参考/近端原始采样），
//! 对比实际引擎与「理想时域 NLMS」的逐秒 ERLE，用来判断「没消掉」是算法问题还是素材/链路问题。
//!
//! 素材不存在时直接跳过（CI 上没有这些文件），因此不影响常规回归。
//! 跑法：`cargo test -p micweave-aec --release --test offline_material -- --nocapture`

use micweave_aec::{AecEngine, PfdaAec, PfdaConfig};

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
fn nlms_echo_cancel(mic: &[f32], far: &[f32], lag: usize, taps: usize, mu: f64) -> Vec<f32> {
    let mut w = vec![0.0f64; taps];
    let mut x = vec![0.0f64; taps];
    let mut out = vec![0.0f32; mic.len()];
    let mut power = 1e-6f64;
    for n in 0..mic.len() {
        // 回声到达麦克风时刻 n，对应参考的第 n - lag 个样本
        let sample = if n >= lag { far[n - lag] as f64 } else { 0.0 };
        x.copy_within(0..taps - 1, 1);
        x[0] = sample;
        power = 0.9995 * power + 0.0005 * sample * sample;
        let mut y = 0.0f64;
        for (wi, xi) in w.iter().zip(x.iter()) {
            y += wi * xi;
        }
        let e = mic[n] as f64 - y;
        let scale = mu / (power + 1e-9);
        for (wi, xi) in w.iter_mut().zip(x.iter()) {
            *wi += scale * e * xi;
        }
        out[n] = e as f32;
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
        "引擎：延迟估计 {:.1} ms · 置信度 {:.2} · 采信 {}/{} 次 · 相干度 {:.2}",
        diag.estimated_delay_ms,
        diag.delay_confidence,
        diag.delay_updates,
        diag.delay_searches,
        diag.coherence
    );

    // 3) 理想 NLMS 上界（同一延迟，3072 抽头 = 192 ms）
    let nlms = nlms_echo_cancel(&mic[..n], &reference[..n], best.0, 3072, 0.35);

    let sec = rate as usize;
    let e_engine = erle_by_second(&mic[..n], &out_engine[..n], sec);
    let e_nlms = erle_by_second(&mic[..n], &nlms[..n], sec);
    println!("\nsec\t引擎ERLE\t理想NLMS ERLE");
    for (i, (a, b)) in e_engine.iter().zip(e_nlms.iter()).enumerate() {
        println!("{i}\t{a:.1} dB\t\t{b:.1} dB");
    }
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
    println!(
        "均值：引擎 {:.1} dB · 理想 NLMS {:.1} dB",
        mean(&e_engine),
        mean(&e_nlms)
    );

    // 4) 参数扫描：定位到底是步长/归一化还是残余抑制限制了消回量。
    println!("\n== 参数扫描（同一素材，只改一个参数）==");
    for (tag, mut cfg) in [
        ("默认", PfdaConfig::default()),
        (
            "mu=0.35",
            PfdaConfig {
                mu: 0.35,
                ..PfdaConfig::default()
            },
        ),
        (
            "mu=0.2",
            PfdaConfig {
                mu: 0.2,
                ..PfdaConfig::default()
            },
        ),
        (
            "mu=0.05",
            PfdaConfig {
                mu: 0.05,
                ..PfdaConfig::default()
            },
        ),
        (
            "无残余抑制",
            PfdaConfig {
                residual_suppression: 0.0,
                ..PfdaConfig::default()
            },
        ),
        (
            "无泄漏",
            PfdaConfig {
                leakage: 1.0,
                ..PfdaConfig::default()
            },
        ),
        (
            "更多分区(24)",
            PfdaConfig {
                partitions: 24,
                ..PfdaConfig::default()
            },
        ),
        (
            "正则0.3",
            PfdaConfig {
                regularization: 0.3,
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
            "{tag:<14} 均值 {:.1} dB · 末秒 {:.1} dB · 线性 {:.1} dB · 延迟 {:.1} ms · 采信 {}/{}",
            mean(&per),
            per.last().copied().unwrap_or(0.0),
            d.erle_filter_db,
            d.estimated_delay_ms,
            d.delay_updates,
            d.delay_searches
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
}
