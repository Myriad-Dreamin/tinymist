# Proposal

## Why

A page number and a caption often leave readers guessing what a reference points to. Seeing the equation, figure or cited passage in its original context lets them keep their place.

## What Changes

- Show a small window beside an internal link after a short hover or keyboard focus.
- Render the referenced region of a paged document, including offscreen targets. Show a bounded excerpt for HTML fragments.
- Fit the window to the content so a short note takes less room than a figure.
- Preserve ordinary navigation, author titles, external link tooltips and a text fallback.

## Capabilities

### New Capabilities

- `preview-link-hover` covers internal destination previews and tooltip fallback in the built-in viewer.

### Modified Capabilities

None.

## Impact

Only the built-in preview frontend and its tests change. The existing renderer and link metadata provide the required coordinates and descriptions.
