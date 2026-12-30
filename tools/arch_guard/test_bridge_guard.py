#!/usr/bin/env python3
"""Unit tests for tools/arch_guard/bridge_guard.py."""
import unittest

import bridge_guard as bg


class BridgeGuardTests(unittest.TestCase):
    def test_strip_rust_comments_and_strings_filters_shadow_false_positives(self):
        src = r'''
// rtdirectionalshadows:CS_DenoiseSpatialSeparableX
/* nested /* shadow_comment */ still comment */
pub fn parse(g: &Map) -> &'static str {
    let q = '"';
    let bq = b'"';
    let esc = '\'';
    let _k1 = g.get("directional_shadow_quality");
    let _k2 = r#"shadow_soft_shadows"#;
    let _k3 = br"rt_dynamic_shadows";
    "shadow_alpha_tinted_shadows"
}
'''
        stripped = bg.strip_rust_comments_and_strings(src)
        self.assertEqual(len(bg.CODE_ONLY_RE["shadow"].findall(stripped)), 0)
        self.assertEqual(stripped.count("\n"), src.count("\n"))

    def test_strip_rust_comments_and_strings_keeps_real_shadow_code_identifiers(self):
        src = r'''
struct ShadowBuffer {
    shadow_cpu_ptr: *mut u8,
}
fn sync_shadow_copy(buf: &ShadowBuffer) {
    let _label = "not_counted_shadow";
    let _ = buf.shadow_cpu_ptr;
}
'''
        stripped = bg.strip_rust_comments_and_strings(src)
        hits = bg.CODE_ONLY_RE["shadow"].findall(stripped)
        # ShadowBuffer (x2), shadow_cpu_ptr (x2), sync_shadow_copy (x1) = 5; string literal excluded
        self.assertEqual(len(hits), 5)

    def test_const_u32_eval(self):
        src = """
pub(crate) const RVA_BASE: u32 = 0x0653_52f0;
pub(crate) const IDX: u32 = 29;
pub(crate) const RVA_SLOT: u32 = RVA_BASE + IDX * 4;
"""
        env = bg._parse_file_u32_consts(src)
        self.assertEqual(env["RVA_SLOT"], 0x0653_5364)

    def test_relinker_metrics_covers_all_patch_modules(self):
        stats = bg.relinker_metrics()
        by_file = stats["by_file"]
        for expected_mod in (
            "main.rs",
            "cpu_compat_patches.rs",
            "gi3_fullres_sr_patches.rs",
            "r2_03_patches.rs",
            "r2_04_patches.rs",
            "r2_08_patches.rs",
            "r2_09_pc_v2_patches.rs",
            "r2_10_patches.rs",
            "test_harness_patches.rs",
        ):
            self.assertIn(expected_mod, by_file, f"missing module {expected_mod}")
            self.assertGreater(by_file[expected_mod], 0)
        self.assertEqual(stats["total"], sum(by_file.values()))
        # Verify r2_09_pc_v2_patches.rs const RVA resolved accurately
        r209 = [p for p in stats["patches"] if p[2].endswith("r2_09_pc_v2_patches.rs")]
        self.assertEqual(len(r209), 1)
        self.assertEqual(r209[0][1], 0x0653_5364)

    def test_runtime_metrics_zero_shadow_false_positives(self):
        m = bg.runtime_metrics()
        self.assertEqual(m["markers"]["shadow"], 0)
        self.assertEqual(m["markers"]["DepthUavBlitter"], 0)
        self.assertEqual(m["markers_total"], 0)


if __name__ == "__main__":
    unittest.main()
