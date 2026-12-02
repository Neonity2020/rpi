  // ----- Scroll reveal -----
  const revealables = document.querySelectorAll('[data-reveal]');
  if (revealables.length > 0) {
    if ('IntersectionObserver' in window) {
      const observer = new IntersectionObserver(
        (entries) => {
          for (const entry of entries) {
            if (entry.isIntersecting) {
              entry.target.classList.add('revealed');
              observer.unobserve(entry.target);
            }
          }
        },
        { threshold: 0.15, rootMargin: '0px 0px -40px 0px' },
      );
      revealables.forEach((el) => observer.observe(el));
    } else {
      revealables.forEach((el) => el.classList.add('revealed'));
    }
  }

  // ----- Terminal typing effect -----
  const target = document.querySelector<HTMLElement>('.type-target');
  if (target && document.documentElement.classList.contains('motion')) {
    const text = target.dataset.text ?? target.textContent ?? '';
    target.textContent = '';
    window.setTimeout(() => {
      let i = 0;
      const timer = window.setInterval(() => {
        target.textContent = text.slice(0, ++i);
        if (i >= text.length) window.clearInterval(timer);
      }, 28);
    }, 1150);
  }

  // ----- Mobile menu -----
  const toggle = document.querySelector<HTMLButtonElement>('.menu-toggle');
  const nav = document.querySelector<HTMLElement>('#site-nav');

  if (toggle && nav) {
    const closeMenu = () => {
      nav.classList.remove('open');
      toggle.setAttribute('aria-expanded', 'false');
    };

    toggle.addEventListener('click', () => {
      const open = nav.classList.toggle('open');
      toggle.setAttribute('aria-expanded', String(open));
    });

    nav.querySelectorAll('a').forEach((link) => {
      link.addEventListener('click', closeMenu);
    });

    document.addEventListener('keydown', (event) => {
      if (event.key === 'Escape') closeMenu();
    });

    window.addEventListener('resize', () => {
      if (window.innerWidth > 900) closeMenu();
    });
  }
