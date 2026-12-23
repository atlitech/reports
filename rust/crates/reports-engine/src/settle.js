(async (frames, loads) => {
  while (frames-- > 0) await new Promise(resolve => requestAnimationFrame(resolve));
  if (loads) {
    while ([...document.images].some(image => !image.complete)) await new Promise(resolve => setTimeout(resolve, 10));
    await document.fonts.ready;
  }
  const roots = [document];
  for (const root of roots) {
    for (const element of root.querySelectorAll('*')) if (element.shadowRoot) roots.push(element.shadowRoot);
  }
  let ended = 0;
  for (const animation of roots.flatMap(root => root.getAnimations())) {
    if (animation.playState !== 'running' || !(animation.timeline instanceof DocumentTimeline)) continue;
    if (animation.effect.getComputedTiming().endTime === Infinity || animation.playbackRate === 0) continue;
    animation.finish();
    ended++;
  }
  const end = 1e6, animated = ':is(animate, animateMotion, animateTransform, set)';
  for (const svg of roots.flatMap(root => [...root.querySelectorAll('svg')])) {
    if (svg.ownerSVGElement || !svg.querySelector(animated) || svg.animationsPaused() || svg.getCurrentTime() >= end) continue;
    if (svg.querySelector(`${animated}:is([repeatCount=indefinite], [repeatDur=indefinite])`)) continue;
    svg.setCurrentTime(end);
    ended++;
  }
  return ended > 0;
})
