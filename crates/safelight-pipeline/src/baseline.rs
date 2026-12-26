//! How much exposure Camera Raw and Lightroom add to an unedited raw, per camera (the
//! `BaselineExposure` Adobe writes when it converts one to DNG). Raw files don't carry
//! it, and without it most cameras look darker than they do there.
//!
//! The rows come from RAWmakase's `data/cameras.toml`
//! (<https://github.com/pch/rawmakase>, commit c0e5708), read from DNGs Adobe DNG
//! Converter made:
//!
//! > MIT License. Copyright (c) 2026 RAWmakase contributors.
//! >
//! > Permission is hereby granted, free of charge, to any person obtaining a copy of
//! > this software and associated documentation files (the "Software"), to deal in the
//! > Software without restriction, including without limitation the rights to use, copy,
//! > modify, merge, publish, distribute, sublicense, and/or sell copies of the Software,
//! > and to permit persons to whom the Software is furnished to do so, subject to the
//! > following conditions: The above copyright notice and this permission notice shall be
//! > included in all copies or substantial portions of the Software. THE SOFTWARE IS
//! > PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
//! > LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
//! > NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
//! > CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
//! > OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR
//! > OTHER DEALINGS IN THE SOFTWARE.
//!
//! The Canon 700D, R5 and R6 Mark II are more precise, from Lightroom's own DNGs.
//!
//! Not covered: Fujifilm's DR200/DR400 and Canon's Highlight Tone Priority, which
//! expose darker on purpose; those photos stay about that much darker.

/// `(make, model names, EV, white − black the EV was read at, lowest normal ISO)`, names
/// as [`key`] writes them. Adobe moves a Canon's value with the white level it takes
/// (which depends on ISO and aperture) so that the same sensor reading stays equally
/// bright; 0 means the value holds as is. Below the lowest normal ISO (0: none), Camera
/// Raw takes a stop off.
type Row = (&'static str, &'static [&'static str], f32, u32, u32);

/// Canon's range for the fallback, and the median of the Canon rows there.
const CANON_RANGE: f32 = 12953.0;
#[rustfmt::skip]
const ROWS: &[Row] = &[
    ("canon", &["eos100d"], -0.1, 10230, 0),
    ("canon", &["eos1100d", "eosrebelt3"], -0.5, 9175, 0),
    ("canon", &["eos1200d", "eosrebelt5"], -0.35, 10234, 0),
    ("canon", &["eos1300d", "eosrebelt6", "eoskissx80"], -0.2, 10234, 0),
    ("canon", &["eos1500d", "eos2000d", "eosrebelt7", "eoskissx90"], -0.1, 10232, 0),
    ("canon", &["eos1dmarkiin"], 0.25, 3583, 0),
    ("canon", &["eos1dxmarkii"], 0.4, 12840, 0),
    ("canon", &["eos1dxmarkiii"], 0.4, 15538, 0),
    ("canon", &["eos200d"], 0.0, 11381, 0),
    ("canon", &["eos250d"], -0.1, 11095, 0),
    ("canon", &["eos3000d", "eos4000d", "eosrebelt100"], -0.2, 10234, 0),
    ("canon", &["eos30d"], 0.0, 3270, 0),
    ("canon", &["eos450d"], 0.0, 14977, 0),
    ("canon", &["eos500d"], 0.4, 14577, 0),
    ("canon", &["eos550d"], -0.35, 10232, 0),
    ("canon", &["eos5d"], 0.25, 3570, 0),
    ("canon", &["eos5dmarkii"], 0.4, 14577, 0),
    ("canon", &["eos5dmarkiii"], 0.25, 12953, 0),
    ("canon", &["eos5dmarkiv"], 0.15, 13497, 0),
    ("canon", &["eos5dsr"], 0.15, 12419, 0),
    ("canon", &["eos600d"], 0.0, 12953, 0),
    ("canon", &["eos60d"], -0.35, 10232, 0),
    ("canon", &["eos650d"], -0.1, 10230, 0),
    ("canon", &["eos6d"], 0.25, 12953, 0),
    ("canon", &["eos6dmarkii"], 0.25, 14045, 0),
    ("canon", &["eos700d", "eosrebelt5i"], 0.25, 12953, 0),
    ("canon", &["eos70d"], -0.1, 10228, 0),
    ("canon", &["eos750d", "eosrebelt6i"], -0.15, 9718, 0),
    ("canon", &["eos77d"], 0.3, 12290, 0),
    ("canon", &["eos7d"], -0.2, 11553, 0),
    ("canon", &["eos7dmarkii"], -0.05, 11353, 0),
    ("canon", &["eos800d", "eosrebelt7i"], 0.0, 11381, 0),
    ("canon", &["eos80d"], 0.0, 11381, 0),
    ("canon", &["eos850d"], -0.45, 11095, 0),
    ("canon", &["eos90d"], 0.15, 12524, 0),
    ("canon", &["eosm100"], -0.05, 0, 0),
    ("canon", &["eosm200"], -0.1, 11096, 0),
    ("canon", &["eosm5"], 0.25, 15488, 0),
    ("canon", &["eosm50"], 0.0, 11382, 0),
    ("canon", &["eosm50markii"], -0.35, 8390, 0),
    ("canon", &["eosm6markii"], -0.2, 8804, 0),
    ("canon", &["eosr"], 0.4, 13498, 0),
    ("canon", &["eosr10"], 0.4, 15872, 0),
    ("canon", &["eosr100"], -0.4, 8391, 0),
    ("canon", &["eosr3"], 0.1, 0, 0),
    ("canon", &["eosr5"], 0.52, 15874, 0),
    ("canon", &["eosr50"], 0.3, 15872, 0),
    ("canon", &["eosr50v"], 0.4, 15872, 0),
    ("canon", &["eosr5markii"], 0.5, 15872, 0),
    ("canon", &["eosr6"], 0.35, 15872, 0),
    ("canon", &["eosr6markii"], 0.27, 13496, 0),
    ("canon", &["eosr6markiii"], 0.25, 13483, 0),
    ("canon", &["eosr7"], 0.4, 15873, 0),
    ("canon", &["eosr8"], 0.25, 0, 0),
    ("canon", &["eosr8markii"], 0.25, 15872, 0),
    ("canon", &["eosrp"], 0.3, 14045, 0),
    ("canon", &["powershotg1xmarkiii"], 0.25, 15488, 0),
    ("canon", &["powershotg5xmarkii"], 0.15, 12287, 0),
    ("canon", &["powershotg7xmarkii"], 0.35, 13952, 0),
    ("canon", &["powershotg7xmarkiii"], 0.15, 12287, 0),
    ("canon", &["powershotg9xmarkii"], 0.25, 13952, 0),
    ("canon", &["powershotv1"], 0.15, 12524, 0),
    ("fujifilm", &["gfx100"], 0.0, 0, 0),
    ("fujifilm", &["gfx100ii"], 0.0, 0, 0),
    ("fujifilm", &["gfx100rf"], 0.0, 0, 0),
    ("fujifilm", &["gfx100s"], 0.0, 0, 0),
    ("fujifilm", &["gfx100sii"], 0.0, 0, 0),
    ("fujifilm", &["gfx50r"], 0.0, 0, 0),
    ("fujifilm", &["gfx50s"], 0.0, 0, 0),
    ("fujifilm", &["gfx50sii"], 0.0, 0, 0),
    ("fujifilm", &["x100f"], 0.15, 0, 0),
    ("fujifilm", &["x100v"], 0.05, 0, 0),
    ("fujifilm", &["x100vi"], -0.1, 0, 0),
    ("fujifilm", &["x70"], -0.05, 0, 0),
    ("fujifilm", &["xa10"], -0.1, 0, 0),
    ("fujifilm", &["xa3"], -0.1, 0, 0),
    ("fujifilm", &["xa5"], -0.25, 0, 0),
    ("fujifilm", &["xa7"], -0.15, 0, 0),
    ("fujifilm", &["xe3"], 0.15, 0, 0),
    ("fujifilm", &["xe4"], 0.05, 0, 0),
    ("fujifilm", &["xe5"], 0.0, 0, 0),
    ("fujifilm", &["xf10"], -0.25, 0, 0),
    ("fujifilm", &["xh1"], 0.2, 0, 0),
    ("fujifilm", &["xh2"], -0.15, 0, 0),
    ("fujifilm", &["xh2s"], -0.05, 0, 0),
    ("fujifilm", &["xm5"], 0.05, 0, 0),
    ("fujifilm", &["xpro2"], 0.15, 0, 0),
    ("fujifilm", &["xpro3"], 0.05, 0, 0),
    ("fujifilm", &["xs10"], -0.1, 0, 0),
    ("fujifilm", &["xs20"], -0.05, 0, 0),
    ("fujifilm", &["xt100"], -0.25, 0, 0),
    ("fujifilm", &["xt2"], 0.15, 0, 0),
    ("fujifilm", &["xt20"], 0.15, 0, 0),
    ("fujifilm", &["xt200"], -0.15, 0, 0),
    ("fujifilm", &["xt3"], 0.05, 0, 0),
    ("fujifilm", &["xt30"], 0.1, 0, 0),
    ("fujifilm", &["xt30ii"], -0.05, 0, 0),
    ("fujifilm", &["xt30iii"], 0.05, 0, 0),
    ("fujifilm", &["xt4"], 0.05, 0, 0),
    ("fujifilm", &["xt5"], -0.1, 0, 0),
    ("fujifilm", &["xt50"], 0.0, 0, 0),
    ("hasselblad", &["cfv100c"], -0.25, 0, 0),
    ("hasselblad", &["x2d100c100c", "x2d100c"], -0.25, 0, 0),
    ("leica", &["clux"], 0.1, 0, 0),
    ("leica", &["dlux7"], 0.25, 0, 0),
    ("leica", &["vlux5"], 0.0, 0, 0),
    ("nikon", &["coolpixa1000"], -0.1, 0, 0),
    ("nikon", &["coolpixb700"], -0.25, 0, 0),
    ("nikon", &["coolpixp1000"], -0.3, 0, 0),
    ("nikon", &["coolpixp1100"], -0.3, 0, 0),
    ("nikon", &["coolpixp950"], -0.3, 0, 0),
    ("nikon", &["d300"], 0.5, 0, 0),
    ("nikon", &["d3000"], 0.0, 0, 0),
    ("nikon", &["d3100"], 0.0, 0, 0),
    ("nikon", &["d3200"], 0.35, 0, 0),
    ("nikon", &["d3300"], 0.35, 0, 0),
    ("nikon", &["d3400"], 0.35, 0, 0),
    ("nikon", &["d3500"], 0.2, 0, 0),
    ("nikon", &["d4"], 0.25, 0, 0),
    ("nikon", &["d5"], 0.35, 0, 0),
    ("nikon", &["d500"], 0.35, 0, 0),
    ("nikon", &["d5100"], 0.0, 0, 0),
    ("nikon", &["d5200"], 0.35, 0, 0),
    ("nikon", &["d5300"], 0.35, 0, 0),
    ("nikon", &["d5500"], 0.2, 0, 0),
    ("nikon", &["d5600"], 0.2, 0, 0),
    ("nikon", &["d6"], 0.25, 0, 0),
    ("nikon", &["d60"], -0.5, 0, 0),
    ("nikon", &["d600"], 0.35, 0, 0),
    ("nikon", &["d610"], 0.35, 0, 0),
    ("nikon", &["d700"], 0.5, 0, 0),
    ("nikon", &["d7000"], 0.0, 0, 0),
    ("nikon", &["d7100"], 0.35, 0, 0),
    ("nikon", &["d7200"], 0.35, 0, 0),
    ("nikon", &["d750"], 0.1, 0, 0),
    ("nikon", &["d7500"], 0.35, 0, 0),
    ("nikon", &["d780"], 0.2, 0, 0),
    ("nikon", &["d80"], -0.5, 0, 0),
    ("nikon", &["d800"], 0.35, 0, 0),
    ("nikon", &["d810"], 0.35, 0, 0),
    ("nikon", &["d850"], 0.35, 0, 0),
    ("nikon", &["d90"], 0.25, 0, 0),
    ("nikon", &["df"], 0.25, 0, 0),
    ("nikon", &["z30"], 0.3, 0, 0),
    ("nikon", &["z5"], 0.2, 0, 0),
    ("nikon", &["z50"], 0.35, 0, 0),
    ("nikon", &["z502"], 0.25, 0, 0),
    ("nikon", &["z52"], 0.2, 0, 0),
    ("nikon", &["z6"], 0.2, 0, 0),
    ("nikon", &["z62"], 0.2, 0, 0),
    ("nikon", &["z63"], 0.25, 0, 0),
    ("nikon", &["z7"], 0.15, 0, 0),
    ("nikon", &["z72"], 0.15, 0, 0),
    ("nikon", &["z8"], 0.2, 0, 0),
    ("nikon", &["z9"], 0.2, 0, 0),
    ("nikon", &["zf"], 0.2, 0, 0),
    ("nikon", &["zfc"], 0.25, 0, 0),
    ("olympus", &["em10markiii"], 0.5, 0, 0),
    ("olympus", &["em10markiiis"], 0.5, 0, 0),
    ("olympus", &["em10markiv"], 0.5, 0, 0),
    ("olympus", &["em1markii"], 0.8, 0, 0),
    ("olympus", &["em1markiii"], 0.3, 0, 0),
    ("olympus", &["em1x"], 0.3, 0, 0),
    ("olympus", &["em5markiii"], 0.3, 0, 0),
    ("olympus", &["ep7"], 0.3, 0, 0),
    ("olympus", &["epl10"], 0.5, 0, 0),
    ("olympus", &["epl8"], 0.5, 0, 0),
    ("olympus", &["epl9"], 0.5, 0, 0),
    ("olympus", &["penf"], 0.65, 0, 0),
    ("olympus", &["tg5"], 0.1, 0, 0),
    ("olympus", &["tg6"], -0.2, 0, 0),
    ("omdigital", &["om1"], 0.35, 0, 0),
    ("omdigital", &["om1markii"], 0.35, 0, 0),
    ("omdigital", &["om3"], 0.35, 0, 0),
    ("omdigital", &["om5"], 0.3, 0, 0),
    ("omdigital", &["om5markii"], 0.3, 0, 0),
    ("omdigital", &["tg7"], -0.2, 0, 0),
    ("panasonic", &["dcfz1000m2", "dcfz10002"], 0.0, 0, 0),
    ("panasonic", &["dcfz80", "dcfz82"], -0.5, 0, 0),
    ("panasonic", &["dcg100", "dcg100d", "dcg110"], 0.25, 0, 0),
    ("panasonic", &["dcg9"], 0.65, 0, 0),
    ("panasonic", &["dcg90"], 0.25, 0, 0),
    ("panasonic", &["dcg95", "dcg91", "dcg95d", "dcg97"], 0.25, 0, 0),
    ("panasonic", &["dcg9m2"], 0.0, 0, 0),
    ("panasonic", &["dcgf10", "dcgx880"], 0.0, 0, 0),
    ("panasonic", &["dcgf9", "dcgx800", "dcgx850"], 0.0, 0, 0),
    ("panasonic", &["dcgh5"], 0.3, 0, 0),
    ("panasonic", &["dcgh5m2"], 0.75, 0, 0),
    ("panasonic", &["dcgh5s"], -0.75, 0, 0),
    ("panasonic", &["dcgh6"], 0.0, 0, 0),
    ("panasonic", &["dcgh7"], 0.5, 0, 0),
    ("panasonic", &["dcgx9", "dcgx7mk3"], 0.25, 0, 0),
    ("panasonic", &["dclx100m2"], 0.25, 0, 0),
    ("panasonic", &["dcs1"], -0.15, 0, 0),
    ("panasonic", &["dcs1h"], 0.1, 0, 0),
    ("panasonic", &["dcs1m2"], -0.15, 0, 0),
    ("panasonic", &["dcs1m2es"], 0.05, 0, 0),
    ("panasonic", &["dcs1r"], 0.2, 0, 0),
    ("panasonic", &["dcs1rm2"], 0.15, 0, 0),
    ("panasonic", &["dcs5", "dcs5d"], 0.0, 0, 0),
    ("panasonic", &["dcs5m2"], -0.05, 0, 0),
    ("panasonic", &["dcs5m2x"], -0.05, 0, 0),
    ("panasonic", &["dcs9"], -0.05, 0, 0),
    ("panasonic", &["dctz202", "dctz200", "dczs200", "dctz200d", "dczs200d"], 0.1, 0, 0),
    ("panasonic", &["dczs70", "dctz90", "dctz91"], -0.5, 0, 0),
    ("panasonic", &["dczs80", "dctz95", "dctz95d", "dctz96"], -0.5, 0, 0),
    ("panasonic", &["dmcfz2500", "dmcfz2000"], 0.0, 0, 0),
    ("panasonic", &["dmcg7"], 0.0, 0, 0),
    ("panasonic", &["dmcg8", "dmcg80", "dmcg81", "dmcg85"], 0.0, 0, 0),
    ("panasonic", &["dmcgf8"], 0.0, 0, 0),
    ("panasonic", &["dmcgx85", "dmcgx7mk2", "dmcgx80"], 0.0, 0, 0),
    ("panasonic", &["dmclx9", "dmclx10", "dmclx15"], 0.1, 0, 0),
    ("panasonic", &["dmczs100", "dmctx1", "dmctz100", "dmctz101", "dmctz110"], 0.1, 0, 0),
    ("panasonic", &["dmczs60", "dmctz80", "dmctz81"], -0.5, 0, 0),
    ("pentax", &["645z"], -0.5, 0, 0),
    ("pentax", &["k1"], -0.5, 0, 0),
    ("pentax", &["k1markii"], 0.5, 0, 0),
    ("pentax", &["k3markiii"], 0.7, 0, 0),
    ("pentax", &["k70"], 0.5, 0, 0),
    ("pentax", &["kf"], 0.5, 0, 0),
    ("pentax", &["kp"], 0.5, 0, 0),
    ("sony", &["dschx95"], -0.4, 0, 0),
    ("sony", &["dschx99"], -0.4, 0, 0),
    ("sony", &["dscrx0"], -0.25, 0, 0),
    ("sony", &["dscrx0m2"], -0.25, 0, 0),
    ("sony", &["dscrx100"], -0.25, 0, 0),
    ("sony", &["dscrx100m2"], -0.25, 0, 0),
    ("sony", &["dscrx100m5"], -0.25, 0, 0),
    ("sony", &["dscrx100m5a"], -0.25, 0, 0),
    ("sony", &["dscrx100m6"], -0.25, 0, 0),
    ("sony", &["dscrx100m7"], -0.25, 0, 0),
    ("sony", &["dscrx100m7a"], -0.25, 0, 0),
    ("sony", &["dscrx10m3"], -0.15, 0, 0),
    ("sony", &["dscrx10m4"], -0.25, 0, 0),
    ("sony", &["dscrx1rm2"], 0.35, 0, 0),
    ("sony", &["dscrx1rm3"], 0.35, 0, 0),
    ("sony", &["dslra290"], 0.0, 0, 0),
    ("sony", &["ilca99m2"], 0.35, 0, 0),
    ("sony", &["ilce1", "a1"], 0.15, 0, 0),
    ("sony", &["ilce1m2"], 0.15, 0, 0),
    ("sony", &["ilce3000"], 0.35, 0, 0),
    ("sony", &["ilce5000"], 0.35, 0, 0),
    ("sony", &["ilce6000", "a6000"], 0.35, 0, 0),
    ("sony", &["ilce6100", "a6100"], 0.35, 0, 0),
    ("sony", &["ilce6300", "a6300"], 0.35, 0, 0),
    ("sony", &["ilce6400", "a6400", "ilce6400a"], 0.35, 0, 0),
    ("sony", &["ilce6500", "a6500"], 0.35, 0, 0),
    ("sony", &["ilce6600", "a6600"], 0.35, 0, 0),
    ("sony", &["ilce6700", "a6700"], 0.1, 0, 0),
    ("sony", &["ilce7"], 0.35, 0, 100),
    ("sony", &["ilce7c", "a7c"], 0.35, 0, 0),
    ("sony", &["ilce7cm2", "a7cii"], 0.35, 0, 0),
    ("sony", &["ilce7cr", "a7cr"], 0.3, 0, 100),
    ("sony", &["ilce7m2", "a7ii"], 0.35, 0, 0),
    ("sony", &["ilce7m3", "a7iii"], 0.35, 0, 100),
    ("sony", &["ilce7m4", "a7iv"], 0.35, 0, 100),
    ("sony", &["ilce7m5", "a7v"], 0.35, 0, 0),
    ("sony", &["ilce7r"], 0.35, 0, 100),
    ("sony", &["ilce7rm2", "a7rii"], 0.35, 0, 100),
    ("sony", &["ilce7rm3", "a7riii", "ilce7rm3a"], 0.15, 0, 100),
    ("sony", &["ilce7rm4", "a7riv", "ilce7rm4a"], 0.35, 0, 100),
    ("sony", &["ilce7rm5", "a7rv"], 0.35, 0, 0),
    ("sony", &["ilce7rm6", "a7rvi"], 0.35, 0, 0),
    ("sony", &["ilce7s"], 0.35, 0, 0),
    ("sony", &["ilce7sm2", "a7sii"], 0.35, 0, 0),
    ("sony", &["ilce7sm3", "a7siii"], 0.15, 0, 0),
    ("sony", &["ilce9", "a9"], 0.35, 0, 0),
    ("sony", &["ilce9m2", "a9ii"], 0.35, 0, 0),
    ("sony", &["ilce9m3", "a9iii"], 0.25, 0, 0),
    ("sony", &["ilmefx2"], 0.35, 0, 0),
    ("sony", &["ilmefx3"], 0.15, 0, 0),
    ("sony", &["ilmefx30"], 0.1, 0, 0),
    ("sony", &["slta33"], 0.35, 0, 0),
    ("sony", &["slta37"], 0.35, 0, 0),
    ("sony", &["slta77", "slta77v"], 0.35, 0, 0),
    ("sony", &["zv1"], -0.2, 0, 0),
    ("sony", &["zv1m2"], -0.2, 0, 0),
    ("sony", &["zve1"], 0.15, 0, 0),
    ("sony", &["zve10"], 0.35, 0, 0),
    ("sony", &["zve10m2"], 0.1, 0, 0),];

/// Lowercase letters and digits only: "EOS Rebel T5i" → "eosrebelt5i".
fn key(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// The exposure (EV) to add to a raw from this camera whose file doesn't say. `range` is
/// its white level minus its black level. A body that isn't listed gets the median of
/// its make's (off by 0.14 EV on average), and a make that isn't, nothing.
pub fn exposure(make: &str, model: &str, range: f32, iso: Option<u32>) -> f32 {
    let (make, model) = (key(make), key(model));
    // "Canon EOS R5" and "EOS R5" are the same; so are "OM Digital Solutions" and
    // "OM Digital".
    let model = model.strip_prefix(&make).unwrap_or(&model);
    let make = if make.starts_with("omdigital") {
        "omdigital"
    } else {
        &make
    };
    let of_make = || ROWS.iter().filter(|r| r.0 == make);
    let at = |ev: f32, read_at: f32| {
        if read_at > 0.0 && range > 0.0 {
            ev + (range / read_at).log2()
        } else {
            ev
        }
    };
    if let Some(&(_, _, ev, read_at, lowest)) = of_make().find(|r| r.1.contains(&model)) {
        let extended = lowest > 0 && iso.is_some_and(|i| i > 0 && i < lowest);
        return at(ev, read_at as f32) - if extended { 1.0 } else { 0.0 };
    }
    let mut known: Vec<f32> = of_make()
        // (12-bit bodies count on another scale.)
        .filter(|r| make != "canon" || r.3 > 8000)
        .map(|r| {
            if r.3 > 0 {
                r.2 - (r.3 as f32 / CANON_RANGE).log2()
            } else {
                r.2
            }
        })
        .collect();
    if known.is_empty() {
        return 0.0;
    }
    known.sort_by(f32::total_cmp);
    let median = known[known.len() / 2];
    if make == "canon" && range > 8000.0 {
        at(median, CANON_RANGE)
    } else {
        median
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_what_lightroom_writes() {
        // (white, black, BaselineExposure) from Lightroom's DNGs of a 700D / T5i.
        for (white, black, ev) in [
            (15000.0, 2047.0, 0.25),
            (12982.0, 2047.0, 0.01),
            (12747.0, 2047.0, -0.03),
            (12629.0, 2047.0, -0.04),
            (12277.0, 2047.0, -0.09),
            (11864.0, 2048.0, -0.15),
            (11543.0, 2048.0, -0.20),
            (11222.0, 2048.0, -0.25),
        ] {
            for model in ["EOS Rebel T5i", "Canon EOS 700D"] {
                let got = exposure("Canon", model, white - black, Some(100));
                assert!((got - ev).abs() < 0.015, "{white}: {got} for {ev}");
            }
        }
        assert!((exposure("Canon", "EOS R5", 15874.0, None) - 0.52).abs() < 0.01);
        assert!((exposure("Canon", "EOS R6 Mark II", 14376.0, None) - 0.36).abs() < 0.01);
    }

    #[test]
    fn unlisted_cameras_get_their_makes_median_and_unknown_makes_nothing() {
        let sony = exposure("Sony", "ILCE-99", 15000.0, None);
        assert!((0.2..0.4).contains(&sony), "{sony}");
        let canon = exposure("Canon", "EOS 999D", 12953.0, None);
        assert!((0.1..0.5).contains(&canon), "{canon}");
        assert_eq!(exposure("Acme", "One", 15000.0, None), 0.0);
        // A stop less at extended low ISO, where that's known.
        let (a7, base) = ("ILCE-7M3", exposure("Sony", "ILCE-7M3", 1.0, Some(100)));
        assert!(exposure("Sony", a7, 1.0, Some(50)) <= base);
    }

    #[test]
    fn rows_are_well_formed() {
        let mut seen = std::collections::HashSet::new();
        for (make, names, ev, range, _) in ROWS {
            assert_eq!(*make, key(make));
            assert!(ev.abs() <= 1.0, "{names:?}");
            assert!(*range == 0 || *range > 1000, "{names:?}");
            for n in *names {
                assert_eq!(*n, key(n));
                assert!(seen.insert((make, n)), "{make} {n} twice");
            }
        }
    }
}
