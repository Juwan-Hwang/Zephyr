# Unlock-check service logos: sources and terms

All files were downloaded on 2026-12-17 (Asia/Shanghai) from the brand's own site,
brand kit or official app listing, except where marked Simple Icons. None was drawn
or traced by hand. After download each SVG was cleaned (comments, editor metadata,
scripts, `<style>`/`@media` blocks removed; svgo 3.3.5 multipass, precision 3) and
checked to be self-contained (no external `href`, no `<foreignObject>`, explicit
`viewBox`). Some files were also adapted, as their rows below record: CSS
variables resolved and light/dark versions split, fills set or recoloured for a
theme, wordmark paths dropped, and the `viewBox` fitted to the mark. PNGs were only downscaled to 96 px and stripped of metadata.

`../logos.js` embeds these files as data URIs. After changing a file run
`node scripts/build-unlock-logos.mjs` (from `apps/desktop`); `model.test.js` fails
when the module and the files differ.

**Trademarks.** Every logo here is a trademark of its owner. Zephyr uses them only
to name the service being checked (nominative use), with no claim of affiliation
or endorsement. These files are NOT covered by Zephyr's own licence. Several owners'
guidelines say their marks may not be used without permission; see the notes below
before redistributing.

## Theme handling

- **Pair** (`-light` / `-dark`): the brand publishes, or its own site renders, a
  black-on-light and a white-on-dark version; the page shows the one matching
  `html.dark` and swaps on theme change without re-rendering.
- **Single**: colour artwork that reads on both themes as published.
- Fit (`model.js` `logo.fit`): `glyph` on a neutral plate, `padded` (artwork with
  its own disc or margin, drawn larger), `wide` (a mark wider than it is tall:
  a wordmark, or Anthropic's A\ mark), `tile` (app icon fills the plate),
  `bare` (no plate; Netflix forbids placing the N in a container).

## Per file

| File(s) | Services | Source (official unless noted) | Light / dark | Terms notes |
|---|---|---|---|---|
| chatgpt-light.svg, chatgpt-dark.svg | ChatGPT, ChatGPT iOS | https://chatgpt.com/cdn/assets/startup-v2/optimized/assets/favicon.6a33781f61.svg (site favicon; its own `prefers-color-scheme` rule switches #000 / #fff, split into two files) | black Blossom / white Blossom | OpenAI brand guidelines https://openai.com/brand/ : use logos exactly as provided, no unapproved colours, no implied endorsement; "Don't use the logo without permission or outside OpenAI's terms". |
| openai-light.svg, openai-dark.svg | OpenAI API, Codex CLI | https://openai.com/favicon.svg (CSS variables for light/dark resolved into two files) | white disc + black Blossom / black disc + white Blossom | Same as above. Codex has no standalone symbol; OpenAI's Codex product logo is Blossom + wordmark. |
| claude.svg | Claude | https://www.claude.com/icon.svg | single (Claude orange) | Anthropic has no public logo licence page that was checked; treat as trademark, nominative use only. |
| anthropic-light.svg, anthropic-dark.svg | Claude API | Anthropic "A\\" mark from the footer of https://www.anthropic.com (inline SVG, `fill=currentColor`, rendered in text colour) | #000 / #fff | Same as Claude. |
| claude-code.png | Claude Code | https://code.claude.com/docs/mintlify-assets/_mintlify/favicons/claude-code/pLsy-mRpNksna2sx/_generated/favicon/android-chrome-192x192.png (official docs favicon; light and dark favicons are byte-identical) | single (tile) | Same as Claude. Claude Code has no separate symbol besides this tile; Simple Icons' `claudecode` pixel mascot was not used. |
| gemini.svg | Gemini | https://www.gstatic.com/lamda/images/gemini_sparkle_aurora_33f86dc0c0257da337c63.svg (linked from gemini.google.com; contains an embedded JPEG gradient) | single | Google brand terms not reviewed in this pass; treat as trademark, nominative use only. |
| ai-studio.png | Gemini API / AI Studio | https://www.gstatic.com/images/branding/productlogos/ai_studio/v1/web-96dp/logo_ai_studio_color_2x_web_96dp.png (aistudio.google.com favicon). The official `ai_studio/v1/192px.svg` exists but is 728 KB of embedded rasters, so the PNG was used. | single | Google, as above. |
| antigravity-light.svg, antigravity-dark.svg | Google Antigravity | https://antigravity.google/favicon.svg (its `prefers-color-scheme` rule white / black disc, split) | white disc / black disc | Google, as above. |
| copilot.png | Microsoft Copilot | https://res.cdn.office.net/officehub/images/content/images/unauth-copilotcom/copilot-mobile-logo-static-286643fc8c.png (from copilot.microsoft.com, 240 px, downscaled). No official SVG found. | single | Microsoft trademark guidelines not reviewed in this pass; treat as trademark, nominative use only. |
| grok-light.svg, grok-dark.svg | Grok | Grok symbol: the two symbol paths of the header logo on https://grok.com (inline SVG, `fill=currentColor`; the "Grok" wordmark paths dropped, viewBox fitted to the symbol) | #000 / #fff | xAI publishes no logo licence that was checked. x.ai now shows a SpaceX-style mark, so the Grok symbol is used for the Grok service. |
| github-light.svg, github-dark.svg | GitHub Copilot | GitHub brand kit https://brand.github.com/GitHub_Logos.zip → `GitHub_Invertocat_Black.svg` / `GitHub_Invertocat_White.svg` | black / white Invertocat | https://github.com/logos : logo only in white or black (grey/green in few cases); do not modify or recolour. https://brand.github.com/brand-identity/copilot : since 2025 Copilot has no standalone logo and the Copilot mascot head is retired, so the Invertocat is used instead of the old Copilot icon. |
| windsurf-light.svg, windsurf-dark.svg | Windsurf | https://exafunction.github.io/public/brand/windsurf-black-symbol.svg and windsurf-white-symbol.svg (linked from https://windsurf.com/brand) | black / white symbol | https://windsurf.com/brand : no recolouring, effects, gradients, outline; keep sufficient contrast. |
| cursor-light.svg, cursor-dark.svg | Cursor | Brand kit https://ptht05hbb1ssoooe.public.blob.vercel-storage.com/assets/brand/cursor-brand-assets.zip (linked from https://cursor.com/brand) → `General Logos/Cube/SVG/CUBE_2D_LIGHT.svg` (#26251e, for light backgrounds) / `CUBE_2D_DARK.svg` (#edecec) | dark cube / light cube | https://cursor.com/brand lists assets only (name: "Cursor"); no written usage restrictions found. |
| netflix.svg | Netflix | N symbol from the header of https://www.netflix.com (inline SVG `n-logo-svg`, with its gradient) | single, no plate | https://brand.netflix.com/en/assets/logos : N always in Netflix Red / Dark Red, do not recolour or flatten, do not place in a shape or container (hence `bare`), contrast ≥ 2.25:1; use subject to https://brand.netflix.com/terms. |
| disney-plus.png | Disney+ | https://static-assets.bamgrid.com/product/disneyplus/favicons/favicon_dis_48x48_@2X.2eebc912779d4f2ee8d9c6204d443ab6.png (disneyplus.com favicon, 96 px). Only other SVG is a single-colour Safari mask icon. | single (tile) | Disney publishes no public logo licence; trademark, nominative use only. |
| youtube.svg | YouTube Premium | https://www.gstatic.com/images/branding/productlogos/youtube/v9/192px.svg (Google product-logo CDN) | single | YouTube brand resources page (https://www.youtube.com/howyoutubeworks/resources/brand-resources/) was reachable but its rules did not render without JavaScript; Google terms as above. |
| prime-video.png | Prime Video | https://m.media-amazon.com/images/G/01/digital/video/DVUI/favicons/apple-touch-icon-152x152.png (primevideo.com touch icon, 96 px). No official SVG found. | single (tile) | Amazon trademark guidelines not reviewed in this pass; treat as trademark, nominative use only. |
| tiktok-light.svg, tiktok-dark.svg | TikTok | **Simple Icons 16.41.0** `tiktok` (CC0; data source https://tiktok.com) https://cdn.jsdelivr.net/npm/simple-icons@16.41.0/icons/tiktok.svg, filled #000 / #fff. TikTok's own site only offers a 32 px colour favicon. | black / white | Simple Icons disclaimer https://github.com/simple-icons/simple-icons/blob/develop/DISCLAIMER.md : CC0 covers the SVG data, not the trademark; users must obtain permission from the brand. |
| bbc-iplayer.svg | BBC iPlayer | iPlayer product icon from the BBC navigation on https://www.bbc.co.uk/iplayer (inline SVG `product-icon`) | single (pinks) | BBC trademark, nominative use only. |
| abema-light.svg, abema-dark.svg | Abema | ABEMA wordmark from https://abema.tv (inline SVG in the header, published in white; the light theme uses the same artwork in black) | black / white wordmark | No public ABEMA logo terms found. The site is geo-restricted outside Japan, so only this page was reachable; the app icon is currently a 10th-anniversary variant and was not used. |
| bilibili.svg | Bilibili 港澳台, Bilibili 仅台湾 | **Simple Icons 16.41.0** `bilibili` (CC0; source https://www.bilibili.com), filled #00A1D6 as in bilibili.com's own favicon | single (blue) | As Simple Icons above. |
| bahamut.png | 巴哈姆特動畫瘋 | App Store icon published by the developer (ONEUP NETWORK CORPORATION) https://apps.apple.com/tw/app/id1102650114 → https://is1-ssl.mzstatic.com/image/thumb/Purple221/v4/e9/1d/f6/e91df605-7a70-aee7-98a9-17a71960621f/AppIcon-0-0-1x_U007emarketing-0-8-0-85-220.png/128x128bb.png. ani.gamer.com.tw returned HTTP 403 to every direct fetch. | single (tile) | No public logo terms found. |
| viu.png | Viu | https://www.viu.com/ott/no-service/img/icons/viu.png (viu.com favicon served to regions without service, 100 px). No official SVG reachable (geo-restricted). | single | No public logo terms found. |
