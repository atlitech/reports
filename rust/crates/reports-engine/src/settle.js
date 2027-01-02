(async (frames, loads, nameFonts) => {
  while (frames-- > 0) await new Promise(resolve => requestAnimationFrame(resolve));
  if (loads) {
    while ([...document.images].some(image => !image.complete)) await new Promise(resolve => setTimeout(resolve, 10));
    await document.fonts.ready;
  }
  const roots = [document];
  for (const root of roots) {
    for (const element of root.querySelectorAll('*')) if (element.shadowRoot) roots.push(element.shadowRoot);
  }
  // All are looked at before one is ended: after that, Chromium computes every style anew for the next look.
  const ending = roots.flatMap(root => root.getAnimations()).filter(animation =>
    animation.playState === 'running' && animation.timeline instanceof DocumentTimeline &&
    animation.effect.getComputedTiming().endTime !== Infinity && animation.playbackRate !== 0);
  for (const animation of ending) animation.finish();
  let ended = ending.length;
  const end = 1e6, animated = ':is(animate, animateMotion, animateTransform, set)';
  for (const svg of roots.flatMap(root => [...root.querySelectorAll('svg')])) {
    if (svg.ownerSVGElement || !svg.querySelector(animated) || svg.animationsPaused() || svg.getCurrentTime() >= end) continue;
    if (svg.querySelector(`${animated}:is([repeatCount=indefinite], [repeatDur=indefinite])`)) continue;
    svg.setCurrentTime(end);
    ended++;
  }
  // What a script still adds after the end of an animation is there in the last round.
  if (!ended) nameFonts();
  return ended > 0;
})
