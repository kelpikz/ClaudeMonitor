# Smaller stand-ins for library parts

Slint always asks for the parts below, and it has no option to leave them out. The
`[patch.crates-io]` section of `rust/Cargo.toml` puts these smaller copies in their place.

| Folder | What is left out | What the user sees | Saves |
| --- | --- | --- | --- |
| `icu_segmenter_data` | Word lists for Thai, Lao, Khmer, Burmese, Chinese, and Japanese | Thai, Lao, Khmer, and Burmese lines break only at spaces. Chinese and Japanese lines still break correctly. A double-click can select a wrong part of a word in these languages. | 3 MB |
| `zune-jpeg` | The JPEG decoder | A JPEG image does not load. The application has none. | 0.3 MB |
| `image-webp` | The WebP decoder | A WebP image inside an SVG is not drawn. The application has none. | 0.1 MB |
| `gif` | The GIF decoder | A GIF image inside an SVG is not drawn. The application has none. | 0.02 MB |

`crates/claudemonitor-app/tests/text_segmentation.rs` and `image_formats.rs` test these limits.

## When you update Slint

Cargo ignores a stand-in when its version no longer matches, and it prints the warning
"patch was not used in the crate graph". The executable then becomes larger, but it still works.

- `icu_segmenter_data`: run `tools/slim_icu_segmenter_data.py` from the repository root.
- `zune-jpeg`, `image-webp`, `gif`: set `version` to the new version. Add a function if the build asks for one.
