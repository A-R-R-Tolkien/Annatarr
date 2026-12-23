<script lang="ts">
  let { row }: { row: HTMLElement } = $props();
  let previous = $state(false);
  let next = $state(false);

  $effect(() => {
    const update = () => {
      previous = row.scrollLeft > 1;
      next = row.scrollLeft + row.clientWidth < row.scrollWidth - 1;
    };
    const observer = new ResizeObserver(update);
    observer.observe(row);
    if (row.firstElementChild) observer.observe(row.firstElementChild);
    row.addEventListener('scroll', update);
    return () => {
      observer.disconnect();
      row.removeEventListener('scroll', update);
    };
  });

  function move(direction: number) {
    row.scrollBy({
      left: direction * row.clientWidth,
      behavior: matchMedia('(prefers-reduced-motion: reduce)').matches ? 'instant' : 'smooth',
    });
  }
</script>

{#if previous || next}
  <button type="button" aria-label="Previous {row.ariaLabel}" disabled={!previous} onclick={() => move(-1)}>←</button>
  <button type="button" aria-label="Next {row.ariaLabel}" disabled={!next} onclick={() => move(1)}>→</button>
{/if}
