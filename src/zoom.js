export function enableZoom(imgElement) {
  let scale = 1;
  let panning = false;
  let pointX = 0;
  let pointY = 0;
  let startX = 0;
  let startY = 0;

  // Touch state
  let touchPanning = false;
  let touchStartX = 0;
  let touchStartY = 0;
  let touchMoved = false;
  let prevPinchDist = 0;
  let prevMidX = 0;
  let prevMidY = 0;
  let lastTapTime = 0;
  let lastTapX = 0;
  let lastTapY = 0;

  function setTransform() {
    imgElement.style.transform = `translate(${pointX}px, ${pointY}px) scale(${scale})`;
  }

  function updateCursor() {
    imgElement.style.cursor = scale > 1 ? 'grab' : 'zoom-in';
  }

  function zoomAtPoint(clientX, clientY, targetScale) {
    const clamped = Math.min(10, Math.max(1, targetScale));
    if (clamped <= 1) {
      scale = 1;
      pointX = 0;
      pointY = 0;
    } else {
      const rect = imgElement.getBoundingClientRect();
      pointX += (clientX - rect.left) * (1 - clamped / scale);
      pointY += (clientY - rect.top) * (1 - clamped / scale);
      scale = clamped;
    }
    setTransform();
    updateCursor();
  }

  // Mouse Pan
  imgElement.addEventListener('mousedown', function (e) {
    e.preventDefault();
    if (scale === 1) return; // Don't pan if not zoomed
    startX = e.clientX - pointX;
    startY = e.clientY - pointY;
    panning = true;
    imgElement.style.cursor = 'grabbing';
  });

  window.addEventListener('mouseup', function () {
    panning = false;
    updateCursor();
  });

  window.addEventListener('mousemove', function (e) {
    if (!panning) return;
    pointX = e.clientX - startX;
    pointY = e.clientY - startY;
    setTransform();
  });

  // Mouse Double-Click Zoom
  imgElement.addEventListener('dblclick', function (e) {
    e.preventDefault();
    if (scale > 1) {
      zoomAtPoint(e.clientX, e.clientY, 1);
    } else {
      zoomAtPoint(e.clientX, e.clientY, 3);
    }
  });

  // Mouse Wheel Zoom
  imgElement.addEventListener('wheel', function (e) {
    e.preventDefault();
    const delta = e.deltaY > 0 ? -1 : 1;
    const nextScale = delta > 0 ? scale * 1.2 : scale / 1.2;
    zoomAtPoint(e.clientX, e.clientY, nextScale);
  }, { passive: false });

  // Touch Gestures: Pinch-to-Zoom, 1-Finger Pan (when zoomed), Double-Tap
  imgElement.addEventListener('touchstart', function (e) {
    if (e.touches.length === 2) {
      e.preventDefault();
      touchPanning = false;
      touchMoved = true;
      const t0 = e.touches[0];
      const t1 = e.touches[1];
      prevPinchDist = Math.hypot(t1.clientX - t0.clientX, t1.clientY - t0.clientY);
      prevMidX = (t0.clientX + t1.clientX) / 2;
      prevMidY = (t0.clientY + t1.clientY) / 2;
    } else if (e.touches.length === 1) {
      const t = e.touches[0];
      touchStartX = t.clientX;
      touchStartY = t.clientY;
      touchMoved = false;
      if (scale > 1) {
        e.preventDefault();
        startX = t.clientX - pointX;
        startY = t.clientY - pointY;
        touchPanning = true;
      } else {
        touchPanning = false;
      }
    }
  }, { passive: false });

  imgElement.addEventListener('touchmove', function (e) {
    if (e.touches.length === 2) {
      e.preventDefault();
      touchMoved = true;
      const t0 = e.touches[0];
      const t1 = e.touches[1];
      const dist = Math.hypot(t1.clientX - t0.clientX, t1.clientY - t0.clientY);
      const midX = (t0.clientX + t1.clientX) / 2;
      const midY = (t0.clientY + t1.clientY) / 2;

      if (prevPinchDist > 0) {
        const ratio = dist / prevPinchDist;
        const newScale = Math.min(10, Math.max(1, scale * ratio));
        if (newScale <= 1) {
          scale = 1;
          pointX = 0;
          pointY = 0;
        } else {
          const rect = imgElement.getBoundingClientRect();
          pointX += (midX - prevMidX) + (midX - rect.left) * (1 - newScale / scale);
          pointY += (midY - prevMidY) + (midY - rect.top) * (1 - newScale / scale);
          scale = newScale;
        }
        setTransform();
        updateCursor();
      }
      prevPinchDist = dist;
      prevMidX = midX;
      prevMidY = midY;
    } else if (e.touches.length === 1) {
      const t = e.touches[0];
      if (Math.hypot(t.clientX - touchStartX, t.clientY - touchStartY) > 10) {
        touchMoved = true;
      }
      if (touchPanning && scale > 1) {
        e.preventDefault();
        pointX = t.clientX - startX;
        pointY = t.clientY - startY;
        setTransform();
      }
    }
  }, { passive: false });

  function handleTouchEnd(e) {
    if (e.touches.length === 1) {
      // Transitioned from 2-finger pinch to 1 finger
      prevPinchDist = 0;
      const t = e.touches[0];
      if (scale > 1) {
        startX = t.clientX - pointX;
        startY = t.clientY - pointY;
        touchPanning = true;
      } else {
        touchPanning = false;
      }
      touchMoved = true;
      return;
    }

    if (e.touches.length === 0) {
      touchPanning = false;
      prevPinchDist = 0;

      // Double-tap detection on single-finger tap
      if (!touchMoved && e.changedTouches.length === 1) {
        const t = e.changedTouches[0];
        const now = Date.now();
        const distFromLastTap = Math.hypot(t.clientX - lastTapX, t.clientY - lastTapY);
        if (now - lastTapTime < 300 && distFromLastTap < 30) {
          e.preventDefault();
          if (scale > 1) {
            zoomAtPoint(t.clientX, t.clientY, 1);
          } else {
            zoomAtPoint(t.clientX, t.clientY, 3);
          }
          lastTapTime = 0;
          return;
        }
        lastTapTime = now;
        lastTapX = t.clientX;
        lastTapY = t.clientY;
      }
    }
  }

  imgElement.addEventListener('touchend', handleTouchEnd, { passive: false });
  imgElement.addEventListener('touchcancel', handleTouchEnd, { passive: false });

  // Reset function to be attached to the element so we can call it when image changes
  imgElement.resetZoom = function () {
    scale = 1;
    pointX = 0;
    pointY = 0;
    setTransform();
    updateCursor();
  };

  imgElement.getZoomState = function () {
    return { scale, pointX, pointY };
  };

  imgElement.setZoomState = function (state) {
    if (!state) return;
    scale = state.scale || 1;
    pointX = state.pointX || 0;
    pointY = state.pointY || 0;
    setTransform();
    updateCursor();
  };

  imgElement.isZoomed = function () {
    return scale > 1;
  };

  updateCursor();
  imgElement.style.transformOrigin = '0 0';
  imgElement.style.touchAction = 'none';
}
