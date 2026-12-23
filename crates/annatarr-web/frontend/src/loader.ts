// The HTML row works independently of this enhancement.
const observer = new IntersectionObserver(entries => {
  for (const { target, isIntersecting } of entries) {
    if (!isIntersecting) continue;
    observer.unobserve(target);
    import('./carousel').then(({ enhance }) => enhance(target));
  }
});
document.querySelectorAll('[data-island="carousel"]').forEach(row => observer.observe(row));
