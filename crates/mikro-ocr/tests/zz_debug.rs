mod common;
use common::*;
use mikro_font::bidi::BaseDirection;
const T: &[&str] = &[
    "USING THE APPLE SOFTWARE. BY USING THE APPLE SOFTWARE, YOU ARE AGREEING",
    "LICENSE, DO NOT USE THE SOFTWARE. Call 555-0100 today.",
    "Pi is 3.14, see www.example.com or e.g. the docs; then stop.",
    "Hello, world! How are you? Fine: thanks.",
];
#[test]
#[ignore]
fn dbg_spaces() {
    for (sp, ins, cw) in [(0.03, false, 320)] {
        let dict = String::from_utf8(asset("en_dict.txt")).unwrap();
        let mut ocr = mikro_ocr::Ocr::from_vecs(asset("en_det.bpk"), asset("en_rec.bpk"), &dict).unwrap();
        ocr.config.space_prob = sp;
        ocr.config.insert_spaces = ins; ocr.config.chunk_width = cw;
        for (fname, px) in [("NotoSans-Regular.ttf", 22), ("NotoSans-Regular.ttf", 15), ("JetBrainsMono-Regular.ttf", 18), ("NotoSans-Bold.ttf", 28)] {
            let mut f = font(fname);
            let mut img = canvas(1300, 40 + 40 * T.len() as u32);
            for (i, l) in T.iter().enumerate() {
                draw(&mut img, &mut f, l, 20, 20 + 40 * i as i32, px, BaseDirection::Ltr);
            }
            let lines = ocr.run(&img, &mut |_| true);
            let mut e = 0;
            for (l, w) in lines.iter().zip(T) { e += edit_distance(&l.text, w); if l.text != *w { eprintln!("   {:?}", l.text); } }
            eprintln!("sp={sp} cw={cw} ins={ins} {fname}@{px}: lines {} edits {e}", lines.len());
        }
    }
    for th in [0.005f32] {
    let dict = String::from_utf8(asset("ar_dict.txt")).unwrap();
    let mut ocr = mikro_ocr::Ocr::from_vecs(asset("en_det.bpk"), asset("ar_rec.bpk"), &dict).unwrap();
    ocr.config.space_prob = th;
    eprintln!("th {th}");
    const A: &[&str] = &["كتاب جديد على الطاولة", "مرحبا بالعالم العربي", "نظام التشغيل يقرأ النص من الصور", "اللغة العربية جميلة جدا"];
    for (fname, px) in [("NotoSansArabic-Regular.ttf", 18), ("NotoSansArabic-Regular.ttf", 26), ("NotoSansArabic-Regular.ttf", 36)] {
        let mut f = font(fname);
        let mut img = canvas(1000, 40 + (px as u32 * 2) * A.len() as u32);
        for (i, l) in A.iter().enumerate() {
            draw(&mut img, &mut f, l, 30, 20 + px as i32 * 2 * i as i32, px, BaseDirection::Rtl);
        }
        let lines = ocr.run(&img, &mut |_| true);
        let mut e = 0;
        for (l, w) in lines.iter().zip(A) { e += edit_distance(&l.text, w); if l.text != *w { eprintln!("   {:?} want {:?}", l.text, w); } }
        eprintln!("ar {fname}@{px}: lines {} edits {e} / {}", lines.len(), A.iter().map(|a| a.chars().count()).sum::<usize>());
    }
    }
}

#[test]
#[ignore]
fn dbg_chunks() {
    let ocr = en();
    let mut f = font("NotoSans-Bold.ttf");
    let mut img = canvas(1300, 40 + 40 * T.len() as u32);
    for (i, l) in T.iter().enumerate() {
        draw(&mut img, &mut f, l, 20, 20 + 40 * i as i32, 28, BaseDirection::Ltr);
    }
    let q = ocr.detect(&img);
    eprintln!("{:?}", q[1]);
    let (v, h) = ocr.debug_chunks(&img, &q[1]);
    eprintln!("h={h}");
    for (c, e) in v { eprintln!("{c:?}: {}", e.iter().map(|(s, x)| format!("{s}@{x:.0}")).collect::<Vec<_>>().join(" ")); }
}
#[test]
#[ignore]
fn dbg_merge() {
    let ocr = en();
    let mut f = font("NotoSans-Bold.ttf");
    let mut img = canvas(1300, 40 + 40 * T.len() as u32);
    for (i, l) in T.iter().enumerate() {
        draw(&mut img, &mut f, l, 20, 20 + 40 * i as i32, 28, BaseDirection::Ltr);
    }
    let q = ocr.detect(&img);
    let (v, h) = ocr.debug_chunks(&img, &q[1]);
    for (c, e) in &v { eprintln!("{c:?}: {}", e.iter().map(|(s, x)| format!("{s}@{x:.0}")).collect::<Vec<_>>().join(" ")); }
    let l = ocr.recognize(&img, &q[1]).unwrap();
    eprintln!("{h} {:?}", l.text);
}
#[test]
#[ignore]
fn dbg_gap() {
    let ocr = en();
    let mut f = font("NotoSans-Regular.ttf");
    let mut img = canvas(1224, 100);
    draw(&mut img, &mut f, "his from at which but have an they you were her she there would their we", 110, 20, 24, BaseDirection::Ltr);
    let q = ocr.detect(&img);
    let (v, h) = ocr.debug_chunks(&img, &q[0]);
    for (c, e) in &v { eprintln!("{c:?}: {}", e.iter().map(|(s, x)| format!("{s}@{x:.0}")).collect::<Vec<_>>().join(" ")); }
    let l = ocr.recognize(&img, &q[0]).unwrap();
    eprintln!("{h} {:?}", l.text);
}
