// The attributes of ARIAMixin that reflect elements
// (https://html.spec.whatwg.org/multipage/common-dom-interfaces.html#reflecting-content-attributes-in-idl-attributes:element),
// loaded on first use (see workers/lazy.rs).
(function (N) {
  'use strict';
  const P = Element.prototype;
  // element -> { content attribute: { refs, list } }: the elements set
  // explicitly (weakly held), and the array last answered.
  const states = new WeakMap();
  const stateOf = (el, attr) => {
    let all = states.get(el);
    if (!all) { all = {}; states.set(el, all); }
    return all[attr] || (all[attr] = { refs: null, list: null });
  };
  // Whether `target` is in the tree of `el` or in one that contains it.
  const inScope = (el, target) => {
    const root = target.getRootNode();
    for (let r = el.getRootNode(); r; r = r.host ? r.host.getRootNode() : null) if (r === root) return true;
    return false;
  };
  const byId = (el, id) => {
    const root = el.getRootNode();
    if (id === '') return null;
    if (root.getElementById) return root.getElementById(id);
    // (A tree without a document or shadow root.)
    return root.id === id ? root : root.querySelector(`#${CSS.escape(id)}`);
  };
  // The elements the attribute stands for; null without the attribute.
  const associated = (el, attr) => {
    const state = stateOf(el, attr);
    // (A change of the attribute forgets the elements set explicitly.)
    if (state.refs && N.isExplicit(el, attr)) {
      return state.refs.map((r) => r.deref()).filter((e) => e && inScope(el, e));
    }
    state.refs = null;
    const value = el.getAttribute(attr);
    if (value === null) return null;
    return value.split(/[\t\n\f\r ]+/).map((id) => byId(el, id)).filter(Boolean);
  };
  const set = (el, attr, elements) => {
    const state = stateOf(el, attr);
    if (elements === null) {
      state.refs = null;
      el.removeAttribute(attr);
      return;
    }
    el.setAttribute(attr, '');
    state.refs = elements.map((e) => new WeakRef(e));
    N.setExplicit(el, attr);
  };
  const check = (o) => { if (!N.isAnyElement(o)) throw new TypeError('Illegal invocation'); return o; };
  const wrong = (name, type) => { throw new TypeError(`Failed to set the '${name}' property on 'Element': ${type}`); };

  Object.defineProperty(P, 'ariaActiveDescendantElement', {
    ...Object.getOwnPropertyDescriptor({
      get ariaActiveDescendantElement() {
        check(this);
        const attr = 'aria-activedescendant';
        const state = stateOf(this, attr);
        if (state.refs && N.isExplicit(this, attr)) return associated(this, attr)[0] || null;
        const id = this.getAttribute(attr);
        return id === null ? null : byId(this, id);
      },
      set ariaActiveDescendantElement(v) {
        check(this);
        if (v === null || v === undefined) { set(this, 'aria-activedescendant', null); return; }
        if (!N.isAnyElement(v)) wrong('ariaActiveDescendantElement', "The provided value is not of type 'Element'.");
        set(this, 'aria-activedescendant', [v]);
      },
    }, 'ariaActiveDescendantElement'),
    enumerable: true,
    configurable: true,
  });
  for (const [name, attr] of [
    ['ariaControlsElements', 'aria-controls'],
    ['ariaDescribedByElements', 'aria-describedby'],
    ['ariaDetailsElements', 'aria-details'],
    ['ariaErrorMessageElements', 'aria-errormessage'],
    ['ariaFlowToElements', 'aria-flowto'],
    ['ariaLabelledByElements', 'aria-labelledby'],
    ['ariaOwnsElements', 'aria-owns'],
  ]) {
    Object.defineProperty(P, name, {
      ...Object.getOwnPropertyDescriptor({
        get [name]() {
          const now = associated(check(this), attr);
          const state = stateOf(this, attr);
          const { list } = state;
          if (now === null) return (state.list = null);
          // The same array while it holds the same elements.
          if (list && list.length === now.length && list.every((e, i) => e === now[i])) return list;
          return (state.list = Object.freeze(now));
        },
        set [name](v) {
          check(this);
          if (v === null || v === undefined) { set(this, attr, null); return; }
          if (typeof v !== 'object' && typeof v !== 'function') wrong(name, 'The provided value cannot be converted to a sequence.');
          if (typeof v[Symbol.iterator] !== 'function') wrong(name, 'The object must have a callable @@iterator property.');
          const elements = [...v];
          if (!elements.every(N.isAnyElement)) wrong(name, "Failed to convert value to 'Element'.");
          set(this, attr, elements);
        },
      }, name),
      enumerable: true,
      configurable: true,
    });
  }
})
