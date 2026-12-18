# potto identity

The README wordmark contains only the lowercase letters `potto`, with no
accompanying symbol or decorative background. Its outlined SVG geometry renders
identically across platforms without installed fonts or runtime dependencies.

- `wordmark.svg`: transparent, automatically adapts to `prefers-color-scheme`.
- `wordmark-light.svg`: monochrome dark ink (`#18202D`) for light backgrounds.
- `wordmark-dark.svg`: monochrome pale ink (`#F1F4FA`) for dark backgrounds.
- GitHub READMEs use `<picture>` sources so the wordmark follows GitHub's theme
  while keeping `wordmark.svg` as the fallback.

## Wordmark provenance

Typeset using **URW Gothic Demi** (`URWGothic-Demi.otf`) from
[Artifex urw-base35-fonts](https://github.com/ArtifexSoftware/urw-base35-fonts),
with tracking of `-3` units at a 100-unit type size (matching the sibling
`anyviz` identity), then converted into fixed five-letter SVG `<path>` outlines.
No font binary, webfont, or live font dependency is shipped in this repository.

The upstream font software is distributed under AGPL-3 with a font exception;
see [LICENSE](https://github.com/ArtifexSoftware/urw-base35-fonts/blob/master/LICENSE)
and [COPYING](https://github.com/ArtifexSoftware/urw-base35-fonts/blob/master/COPYING).
Do not treat this repository's MIT license as permission to redistribute the
source font or use it as a webfont. The supplied asset is the fixed wordmark
artwork only.
