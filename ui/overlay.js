const { listen } = window.__TAURI__.event;
const $ = id => document.getElementById(id);

listen('state', ({ payload: [, text] }) => {
  $('status').textContent = text;
  $('status').style.bottom = `${innerHeight - screen.availTop - screen.availHeight + 16}px`; // clear of the taskbar
});

listen('clear', () => {
  $('lines').replaceChildren();
  $('labels').replaceChildren();
});

listen('draw', ({ payload: { shape, label, stay, ...rect } }) => {
  // Rust works in physical pixels, the page in CSS pixels.
  const [x, y, w, h] = [rect.x, rect.y, rect.w, rect.h].map(v => v / devicePixelRatio);
  const { d, at, below } = shapes[shape](x, y, w, h);
  const added = [];
  for (const rim of ['rim', '']) {
    if (!d) break;
    const path = document.createElementNS('http://www.w3.org/2000/svg', 'path');
    path.setAttribute('d', d);
    path.setAttribute('class', rim);
    $('lines').append(path);
    added.push(path);
  }
  if (label) {
    const tag = document.createElement('div');
    tag.className = 'label';
    tag.textContent = label;
    $('labels').append(tag);
    added.push(tag);
    const [tw, th] = [tag.offsetWidth, tag.offsetHeight];
    // Under the shape if there is room, otherwise over it, and always on the screen.
    const top = at[1] + th + 8 > innerHeight ? below - th : at[1];
    tag.style.left = `${Math.max(8, Math.min(at[0] - (shape === 'text' ? 0 : tw / 2), innerWidth - tw - 8))}px`;
    tag.style.top = `${Math.max(8, Math.min(top, innerHeight - th - 8))}px`;
  }
  if (!stay) setTimeout(() => added.forEach(part => part.remove()), 8000);
});

// Each gives the line to draw, where the label goes (its top centre), and the lowest the label may reach if it has to go above.
const shapes = {
  circle(x, y, w, h) {
    // An ellipse through the corners of the rectangle, and a little more.
    const [rx, ry] = [Math.max(w / Math.SQRT2 + 6, 20), Math.max(h / Math.SQRT2 + 6, 20)];
    const [cx, cy] = [x + w / 2, y + h / 2];
    return { d: `M${cx - rx},${cy}a${rx},${ry} 0 1 0 ${2 * rx},0a${rx},${ry} 0 1 0 ${-2 * rx},0`, at: [cx, cy + ry + 8], below: cy - ry - 8 };
  },
  box(x, y, w, h) {
    return { d: `M${x - 6},${y - 6}h${w + 12}v${h + 12}h${-w - 12}z`, at: [x + w / 2, y + h + 14], below: y - 14 };
  },
  arrow(x, y, w, h) {
    const [cx, cy] = [x + w / 2, y + h / 2];
    // From the middle of the screen, where there is always room, to the edge of the rectangle.
    let [ux, uy] = [innerWidth / 2 - cx, innerHeight / 2 - cy];
    const length = Math.hypot(ux, uy);
    [ux, uy] = length > 1 ? [ux / length, uy / length] : [0, 1];
    const edge = Math.min(w / 2 / Math.abs(ux || 1e-9), h / 2 / Math.abs(uy || 1e-9)) + 8;
    const [tx, ty] = [cx + ux * edge, cy + uy * edge];
    const [sx, sy] = [tx + ux * 90, ty + uy * 90];
    const barb = side => `${tx + 16 * (ux * 0.87 - side * uy * 0.5)},${ty + 16 * (uy * 0.87 + side * ux * 0.5)}`;
    return { d: `M${sx},${sy}L${tx},${ty}M${barb(1)}L${tx},${ty}L${barb(-1)}`, at: [sx, uy < -0.3 ? sy - 38 : sy + 8], below: sy - 8 };
  },
  text: (x, y) => ({ at: [x, y], below: y }),
};
