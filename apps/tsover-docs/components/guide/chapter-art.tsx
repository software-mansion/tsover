'use client';

import { useEffect, useRef } from 'react';
import { Shape } from '@/components/guide/shapes';
import type { Chapter } from '@/lib/chapters';

export function ChapterArt({ chapter }: { chapter: Chapter }) {
  const container = useRef<HTMLDivElement>(null);
  const [lhs, rhs] = chapter.operands;
  const operator = chapter.operator;

  useEffect(() => {
    if (!container.current || !navigator.gpu) return;
    const art = container.current;

    const motion = matchMedia('(prefers-reduced-motion: reduce)');
    let visible = false;
    let disposed = false;
    let device: GPUDevice | undefined;
    let frame = 0;
    let time = 0;
    let previous = 0;
    let draws: ((seconds: number) => void)[] = [];

    function stop() {
      cancelAnimationFrame(frame);
      previous = 0;
      art.removeAttribute('data-live');
    }

    function fallback() {
      if (disposed) return;
      draws = [];
      stop();
      device?.destroy();
    }

    function animate(now: number) {
      if (!previous || now - previous >= 1000 / 30) {
        if (previous) time += Math.min(now - previous, 100) / 1000;
        try {
          for (const draw of draws) draw(time);
        } catch {
          fallback();
          return;
        }
        if (!previous) art.setAttribute('data-live', '');
        previous = now;
      }
      frame = requestAnimationFrame(animate);
    }

    async function start() {
      const adapter = await navigator.gpu.requestAdapter();
      if (!adapter || disposed) return;
      const gpu = await adapter.requestDevice();
      if (disposed) {
        gpu.destroy();
        return;
      }
      device = gpu;
      void gpu.lost.then(fallback);
      const [{ createRenderer }, response] = await Promise.all([
        import('@/glass/renderer'),
        fetch(`${process.env.NEXT_PUBLIC_BASE_PATH}/glass/shader.wgsl`),
      ]);
      if (!response.ok || disposed) return fallback();
      const render = await createRenderer(gpu, await response.text());
      if (disposed) return;
      const names = [lhs, operator, rhs] as const;
      const speed = [0.85, 1, -0.75];
      draws = Array.from(art.querySelectorAll('canvas'), (canvas, index) => {
        const draw = render(canvas, names[index]!);
        return (seconds) => draw(seconds * speed[index]!);
      });
      update();
    }

    let started = false;
    function update() {
      stop();
      if (!visible || motion.matches || document.hidden || disposed) return;
      if (draws.length) frame = requestAnimationFrame(animate);
      else if (!started) {
        started = true;
        // The build-time images stay visible if adapter or pipeline creation fails.
        void start().catch(fallback);
      }
    }

    const observer = new IntersectionObserver(([entry]) => {
      visible = !!entry?.isIntersecting;
      update();
    });
    observer.observe(art);
    motion.addEventListener('change', update);
    document.addEventListener('visibilitychange', update);
    return () => {
      disposed = true;
      observer.disconnect();
      motion.removeEventListener('change', update);
      document.removeEventListener('visibilitychange', update);
      stop();
      device?.destroy();
    };
  }, [lhs, operator, rhs]);

  return (
    <div ref={container} className="chapter-art" aria-hidden="true">
      {(
        [
          ['lhs', lhs],
          ['operator', operator],
          ['rhs', rhs],
        ] as const
      ).map(([role, name]) => (
        <div key={role} className={`chapter-art-${role}`} data-shape={name}>
          <Shape name={name} />
          <canvas width={288} height={288} />
        </div>
      ))}
    </div>
  );
}
