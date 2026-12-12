# FerroDroid launcher design

[Current launcher screenshot](images/launcher.png) · [Group controls](../README.md#saved-groups) · [Rust implementation](../crates/ferrodroid-ui/src/home.rs)

The original mockup below shows “Evening run”, an example group of four guests. The implementation uses the local library and saved groups. A fresh installation opens Quick Setup.

![Original Home design showing four stopped guests](images/launcher-concept.png)

## Interaction details

The group menu offers saved groups and quick selections. Checkmarks control which instances to start. Deselecting a member leaves it in the group. Selecting a guest outside the active group switches to a custom selection. The summary uses the selected instances’ template and display settings.

| Current state | Primary action |
| --- | --- |
| Engine offline | Start the engine and wait for a separate launch click |
| Status unavailable | Retry the status query |
| Two running, two stopped | Launch the two stopped guests |
| Frozen guest or failed cleanup | Open Instances for individual actions |
| All running with the display open | Minimize the launcher to reveal the display. Switch windows manually if needed |
| All running with the display closed | Show recovery instructions |

The launcher renders text, status dots, controls and selection marks in egui. It uses Noto Sans or DejaVu Sans when available and falls back to egui's bundled fonts. The cover for a guest depends on its identifier so sorting the library keeps the same illustration.

## Artwork

The built-in Imagegen tool generated the [panorama](../crates/ferrodroid-ui/assets/volcanic-horizon.jpg) and [four-cover texture](../crates/ferrodroid-ui/assets/landscapes.jpg) from the mockup. The panorama is packaged at 2046 × 682 for the initial egui texture limit. The launcher samples each quadrant of the cover texture separately.

<details>
<summary>Design reference and generation prompt</summary>

The built-in Imagegen tool used an offline Home screenshot from a temporary test setup with four guests and their standalone source as a visual reference. The mockup is independent of the Rust UI.

Create a single high fidelity desktop UI design mockup in a 16:10 landscape image, full bleed edge to edge straight-on, every pixel is the native Linux app. This is a new design concept for the FerroDroid Android launcher. Use the supplied screenshot ONLY as a reference for the FerroDroid orange hexagon symbol, the dark palette and the space theme. Completely redesign the proportions, hierarchy and controls according to the spec. Polished professional product design, practical desktop scale, exact alignment, crisp readable Inter-like type, refined small line icons. Quiet graphite near-black base, slate charcoal control surfaces, cream text, tiny status lights. Use vivid tangerine very sparingly for the primary action and selection. No orange glow, no ornamental clutter.

Slim flat navigation bar at top with the orange angular hexagon emblem, bold white 'FerroDroid', then 'Home' active with a thin orange underline, 'Instances', 'Templates', 'Settings'. At right one green dot 'Engine online' then outlined '+ New'.

Below the nav, wide cinematic panorama in the upper third, smoothly fading to black at left and bottom. High detail original painterly sci-fi illustration of a huge pale ivory ringed planet filling the sky on the RIGHT, warm amber sun near horizon, a lone tiny explorer with an orange jacket on a basalt cliff overlooking a vast misty blue volcanic valley. No text over the right half. On left dark area small orange overline 'SAVED GROUP', then large white title 'Evening run' with a tiny down chevron, smaller line '4 instances   /   epic7-base   /   720p'. Under that a solid tangerine button with black play triangle and bold 'Launch 4', followed by restrained secondary 'Edit group'.

Below the panorama is a clear section title 'Selected instances' aligned left, and 'View all →' at right. One horizontal row of FOUR equal width landscape cards in perfect grid spacing. Each has a different very beautiful cinematic illustrated sci-fi landscape crop on top half: frozen blue peaks, orange desert with a moon, teal aurora at a lake, ringed planet above red rock. Each selected with a small orange check square at top left. Each has a solid charcoal lower caption strip with bold unique white name 'guest-1', 'guest-2', 'guest-3', 'guest-4' from left to right, each with a small muted dot and 'Stopped' underneath. Right edge of each caption strip has a horizontal ellipsis options icon. No other icons over the artwork. Beneath the cards a full-width low-profile dark row, stacked-layers outline icon, 'Shared template', 'epic7-base' and at far right 'Manage →'. Bottom slim status bar flush to window edge with 'Display closed' on left and keyboard hints 'F7 Audio    F8 Sync    F9 Grid    F10 Eco' on right. Give space between elements without excessive whitespace. No game characters, no OS window frame, no device mockup, no watermarks, no extra labels.

</details>

<details>
<summary>Panorama generation prompt</summary>

Extract and restore JUST THE WIDE PANORAMIC LANDSCAPE BACKGROUND ARTWORK from the upper hero banner of the reference launcher mockup, as a flat clean edge-to-edge ultra wide 3:1 cinematic panorama. Remove every interface element, typography, checkmark, card, logo, panel, borders and button. Reconstruct the scene hidden by the overlay, exactly match the example framing light palette and style. This will be cropped to its central 4.2:1 horizontal strip so keep critical details in middle 68% height. Match positions: leftmost 30% very dark nearly black cloudy sky over shadowy ridges unobtrusive empty space, amber sun on horizon at 51% x, 47% y, intricate rivers of glowing orange lava running through cold blue hazy mountain valley below it. On right a HUGE pale ivory ringed planet mostly off top right with luminous detailed rings slicing from 54% left at horizon up to the upper right, distant layers of blue craggy mountains, small lone astronaut in orange jacket at 84% x and 51% y, standing on basalt promontory with black rocky outcrop extending off right edge. A crisp and beautiful, delicately hand painted science-fiction vista, identical to the background artwork in the attached image. Full bleed landscape only. Absolutely zero text, zero UI, zero borders or letterboxing.

</details>

<details>
<summary>Cover texture generation prompt</summary>

Extract ONLY the four landscape illustrations on the four lower cards in the supplied image. Deliver one FULL BLEED WIDE 1.86:1 landscape texture atlas with EXACTLY FOUR equal rectangular quadrants edge to edge, two columns by two rows, each 50% width and 50% height, no spaces, no borders, no padding, no rounded corners, no gradient between the four. The four illustrations must touch at the exact image center. Reconstruct the landscapes hidden under the orange ticks and remove ALL UI, icons, checkmarks, captions and text completely. Keep precisely the style, colors, lighting, composition and subject placement of each illustration. TOP LEFT = frozen jagged sharp spire in bright blue snowy mountain range with pale moon to right and snow and ice valley. TOP RIGHT = orange desert with red rock mesas framing a huge molten gold moon against a sunset. BOTTOM LEFT = teal green aurora across dark starry skies above snow-covered mountain range reflecting on turquoise lake with dark pine trees on right. BOTTOM RIGHT = enormous pale ivory ringed planet with slanted rings above a sunlit rust-red rocky canyon with steep right mesa, dark blue sky. Exactly replicate the four illustrated sci-fi landscapes from the four cards using crisp cinematic painterly detail. NO interface elements, no icons or typography, no margins or dividers.

</details>
