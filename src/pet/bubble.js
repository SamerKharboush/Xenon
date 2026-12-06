const ACCENT = '#ff7aa1';
const INK = '#3a2b34';

// Liquid Glass palette for the canvas-drawn bubble (web translation of the
// SwiftUI principles: translucent control surface, specular highlight,
// concentric capsule, tinted chip for the escalation badge).
function glassPalette() {
    const dark = window.matchMedia && window.matchMedia('(prefers-color-scheme: dark)').matches;
    const reduceTransparency = window.matchMedia && window.matchMedia('(prefers-reduced-transparency: reduce)').matches;
    if (reduceTransparency) {
        return {
            base: dark ? '#26232a' : '#fffdf7',
            border: dark ? 'rgba(255,255,255,0.35)' : 'rgba(0,0,0,0.25)',
            highlight: null,
            ink: dark ? '#f3eaf0' : INK,
            chipBg: dark ? 'rgba(255,122,161,0.34)' : 'rgba(255,122,161,0.28)',
            chipInk: dark ? '#ffb3c8' : '#a3123f',
        };
    }
    return {
        base: dark ? 'rgba(38,35,42,0.72)' : 'rgba(255,255,255,0.72)',
        border: dark ? 'rgba(255,255,255,0.16)' : 'rgba(255,255,255,0.65)',
        highlight: dark
            ? 'rgba(255,255,255,0.14)'
            : 'rgba(255,255,255,0.55)',
        ink: dark ? '#f3eaf0' : INK,
        chipBg: dark ? 'rgba(255,122,161,0.34)' : 'rgba(255,122,161,0.28)',
        chipInk: dark ? '#ffb3c8' : '#a3123f',
    };
}

export class Bubble {
    constructor() {
        this.text = null;
        this.tint = null;
        this.shownAt = 0;
        this.hideAfter = 0;
        this.popStart = -1;
        this.escalated = false; // issue #7: show "↑ thinker" tag
        this.reduceMotion = !!(window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches);
    }

    /** Show/clear the escalation tag (no pet-state change). */
    setEscalated(on) {
        this.escalated = !!on;
    }

    show(text, tint = null, durationMs = 0) {
        if (!text) return;
        this.text = String(text).slice(0, 240);
        this.tint = tint;
        this.shownAt = performance.now();
        this.hideAfter = durationMs;
        this.popStart = this.shownAt;
        this.escalated = false; // tag applies to the next speech after escalation
    }

    hide() {
        this.text = null;
        this.tint = null;
    }

    update(now) {
        if (!this.text) return;
        if (this.hideAfter > 0 && now - this.shownAt > this.hideAfter) {
            this.hide();
        }
    }

    draw(ctx, cx, petTopY) {
        if (!this.text) return;
        const now = performance.now();
        const elapsed = now - this.popStart;
        const pop = this.reduceMotion ? 1 : Math.min(1, elapsed / 220);
        const scale = 0.92 + 0.08 * pop;
        const alpha = Math.min(1, elapsed / 140);
        const pal = glassPalette();

        const maxWidth = 250;
        const padding = 11;
        const font = '13px -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif';
        ctx.font = font;

        const words = this.text.split(/\s+/);
        const lines = [];
        let line = '';
        for (const word of words) {
            const test = line ? line + ' ' + word : word;
            if (ctx.measureText(test).width > maxWidth - padding * 2 && line) {
                lines.push(line);
                line = word;
            } else {
                line = test;
            }
        }
        if (line) lines.push(line);

        const lineHeight = 17;
        const chipTag = this.escalated ? '↑ thinker' : '';
        const chipFont = '10px -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif';
        let chipW = 0;
        if (this.escalated) {
            ctx.font = chipFont;
            chipW = ctx.measureText(chipTag).width + 10;
            ctx.font = font;
        }
        const headerH = this.escalated ? 19 : 0; // chip row above the text
        const bubbleW = Math.min(
            maxWidth,
            Math.max(...lines.map((l) => ctx.measureText(l).width), chipW) + padding * 2
        );
        const bubbleH = lines.length * lineHeight + padding * 2 - 4 + headerH;

        const bubbleX = Math.round((320 - bubbleW) / 2);
        let bubbleY = petTopY - bubbleH - 14;
        if (bubbleY < 8) bubbleY = 8;

        ctx.save();
        ctx.globalAlpha = alpha;
        ctx.translate(160, bubbleY + bubbleH / 2);
        ctx.scale(scale, scale);
        ctx.translate(-160, -(bubbleY + bubbleH / 2));

        // soft drop shadow (glass floats above content)
        ctx.save();
        ctx.shadowColor = 'rgba(0,0,0,0.20)';
        ctx.shadowBlur = 14;
        ctx.shadowOffsetY = 4;

        // glass capsule body
        ctx.fillStyle = pal.base;
        roundRect(ctx, bubbleX, bubbleY, bubbleW, bubbleH, 14);
        ctx.fill();

        // tail shares the same material
        ctx.beginPath();
        const tailX = 160;
        const tailY = bubbleY + bubbleH;
        ctx.moveTo(tailX - 8, tailY - 2);
        ctx.lineTo(tailX + 8, tailY - 2);
        ctx.lineTo(tailX, tailY + 9);
        ctx.closePath();
        ctx.fill();
        ctx.restore();

        // brand tint wash (kept subtle so text stays legible)
        if (this.tint) {
            ctx.save();
            roundRect(ctx, bubbleX, bubbleY, bubbleW, bubbleH, 14);
            ctx.clip();
            ctx.globalAlpha = 0.22 * alpha;
            ctx.fillStyle = this.tint;
            ctx.fillRect(bubbleX, bubbleY, bubbleW, bubbleH);
            ctx.restore();
        }

        // specular highlight across the top edge
        if (pal.highlight) {
            ctx.save();
            roundRect(ctx, bubbleX, bubbleY, bubbleW, bubbleH, 14);
            ctx.clip();
            const grad = ctx.createLinearGradient(0, bubbleY, 0, bubbleY + bubbleH * 0.55);
            grad.addColorStop(0, pal.highlight);
            grad.addColorStop(1, 'rgba(255,255,255,0)');
            ctx.fillStyle = grad;
            ctx.fillRect(bubbleX, bubbleY, bubbleW, bubbleH * 0.55);
            ctx.restore();
        }

        // hairline border
        ctx.strokeStyle = pal.border;
        ctx.lineWidth = 1;
        roundRect(ctx, bubbleX + 0.5, bubbleY + 0.5, bubbleW - 1, bubbleH - 1, 14);
        ctx.stroke();

        // text
        ctx.fillStyle = pal.ink;
        ctx.textAlign = 'left';
        ctx.textBaseline = 'top';
        ctx.font = font;
        for (let i = 0; i < lines.length; i++) {
            const lx = bubbleX + padding;
            const ly = bubbleY + padding + headerH + i * lineHeight;
            ctx.fillText(lines[i], lx, ly);
        }

        // Escalation badge (issue #7): "↑ thinker" as a tinted chip,
        // no pet-state change.
        if (this.escalated) {
            const tx = bubbleX + bubbleW - chipW - 4;
            const ty = bubbleY + 4;
            ctx.fillStyle = pal.chipBg;
            roundRect(ctx, tx, ty, chipW, 14, 7);
            ctx.fill();
            ctx.strokeStyle = 'rgba(255,122,161,0.35)';
            ctx.stroke();
            ctx.fillStyle = pal.chipInk;
            ctx.textBaseline = 'middle';
            ctx.font = chipFont;
            ctx.fillText(chipTag, tx + 5, ty + 7.5);
        }
        ctx.restore();
    }
}

function roundRect(ctx, x, y, w, h, r) {
    const radius = Math.min(r, w / 2, h / 2);
    ctx.beginPath();
    ctx.moveTo(x + radius, y);
    ctx.lineTo(x + w - radius, y);
    ctx.arcTo(x + w, y, x + w, y + radius, radius);
    ctx.lineTo(x + w, y + h - radius);
    ctx.arcTo(x + w, y + h, x + w - radius, y + h, radius);
    ctx.lineTo(x + radius, y + h);
    ctx.arcTo(x, y + h, x, y + h - radius, radius);
    ctx.lineTo(x, y + radius);
    ctx.arcTo(x, y, x + radius, y, radius);
    ctx.closePath();
}

export const BUBBLE_COLORS = Object.freeze({
    speech: '#FFE3EA',
    notice: '#FFF1D6',
    accent: ACCENT,
    ink: INK,
});