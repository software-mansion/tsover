'use client';

import { useEffect, useRef } from 'react';
import { Shape } from '@/components/guide/shapes';
import type { Chapter } from '@/lib/chapters';

type Renderer = typeof import('@/glass/renderer');

export function ChapterArt({ chapter }: { chapter: Chapter }) {
  const container = useRef<HTMLDivElement>(null);
  const [lhs, rhs] = chapter.operands;
  const operator = chapter.operator;

  useEffect(() => {
    if (new URLSearchParams(window.location.search).get('webgpu') === 'off') return;
    if (!container.current || !navigator.gpu) return;
    const art = container.current;

    const motion = matchMedia('(prefers-reduced-motion: reduce)');
    let visible = false;
    let disposed = false;
    let device: GPUDevice | undefined;
    let animation: Awaited<ReturnType<Renderer['createAnimation']>> | undefined;

    function fallback() {
      if (disposed) return;
      disposed = true;
      animation?.destroy();
      device?.destroy();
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
      gpu.addEventListener('uncapturederror', fallback);
      // The exact same TypeGPU bundle is exercised by SwiftShader at build time.
      const url = `${process.env.NEXT_PUBLIC_BASE_PATH}/glass/renderer.js`;
      const { createAnimation }: Renderer = await import(/* turbopackIgnore: true */ url);
      if (disposed) return;
      const result = await createAnimation(gpu, art, [lhs, operator, rhs], fallback);
      if (disposed) return result.destroy();
      animation = result;
      update();
    }

    let started = false;
    function update() {
      if (!visible || motion.matches || document.hidden || disposed) {
        animation?.pause();
        return;
      }
      if (animation) animation.play();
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
      observer.disconnect();
      motion.removeEventListener('change', update);
      document.removeEventListener('visibilitychange', update);
      fallback();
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
