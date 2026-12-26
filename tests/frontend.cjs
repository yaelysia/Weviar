'use strict';
const fs = require('node:fs');
const vm = require('node:vm');
const path = require('node:path');
const test = require('node:test');

// An unfinished mocked request must fail even when it has no active timer.
function checkAsync(name, run) {
    return test(name, {timeout: 10000}, run);
}

function loadScripts(state, ...files) {
    vm.createContext(state);
    const run = (source, filename) => vm.runInContext(source, state, {filename});
    for (const file of files) run(fs.readFileSync(path.join(__dirname, '..', file), 'utf8'), file);
    return run;
}

// One isolated set of controls per VM. Layout and native event ordering are
// tested in Chrome. Returning the handler's result lets a test await a click.
function controls() {
    const elements = new Map();
    function node(tag = 'div', className = '', textContent = '') {
        const listeners = {}, classes = new Set(className.split(/\s+/).filter(Boolean));
        return {
            tag, tagName: tag, textContent, value: '', checked: false, hidden: false, disabled: false,
            children: [], scrollTop: 0, dataset: {}, selectionStart: 0, selectionEnd: 0, clientHeight: 230,
            style: {setProperty(name, value) { this[name] = value; }},
            get className() { return [...classes].join(' '); },
            set className(value) { classes.clear(); for (const name of value.split(/\s+/)) if (name) classes.add(name); },
            classList: {
                contains: name => classes.has(name), add: name => classes.add(name), remove: name => classes.delete(name),
                toggle(name, on = !classes.has(name)) { if (on) classes.add(name); else classes.delete(name); return on; }
            },
            get id() { return this._id; },
            set id(value) { this._id = value; elements.set(value, this); },
            setAttribute(name, value) { this[name] = value; },
            getAttribute(name) { return this[name]; },
            removeAttribute(name) { delete this[name]; },
            toggleAttribute(name, on) { if (on) this[name] = ''; else delete this[name]; },
            get firstChild() { return this.children[0] || this.textContent || null; },
            append(...items) {
                for (const item of items) {
                    if (typeof item === 'string') this.textContent += item;
                    else this.children.push(item);
                }
            },
            prepend(...items) { this.children.unshift(...items); },
            replaceChildren(...items) { this.textContent = ''; this.children = items; this.replacements = (this.replacements || 0) + 1; },
            after() {}, before() {}, closest() { return null; }, scrollIntoView() {},
            contains(el) { return el === this || this.children.some(child => child.contains?.(el)); },
            querySelector(selector) { return this.querySelectorAll(selector)[0] || null; },
            querySelectorAll(selector) {
                if (!selector.startsWith('.')) return [];
                return this.children.filter(child => typeof child === 'object').flatMap(child =>
                    [...(child.className.split(' ').includes(selector.slice(1)) ? [child] : []), ...child.querySelectorAll(selector)]);
            },
            addEventListener(name, fn) { (listeners[name] ??= []).push(fn); },
            dispatchEvent(event) {
                let result;
                for (const fn of listeners[event.type] || []) result = fn.call(this, event);
                return this['on' + event.type]?.(event) ?? result;
            },
            click() { return this.dispatchEvent({type: 'click', target: this}); },
            focus() { document.activeElement = this; this.dispatchEvent({type: 'focus', target: this}); },
            setSelectionRange(start, end) { this.selectionStart = start; this.selectionEnd = end; },
            getBoundingClientRect() { return {top: 500, bottom: 530, right: 700, height: 300}; },
            showModal() { this.open = true; }, close() { this.open = false; },
            showPopover() { this.open = true; }, hidePopover() { this.open = false; }
        };
    }
    function get(id) {
        if (!elements.has(id)) node().id = id;
        return elements.get(id);
    }
    const document = Object.assign(node('document'), {
        body: node('body'), activeElement: null, getElementById: get, createElement: node, createTextNode: text => text
    });
    return {elements, $: get, document, node};
}

function content(node, separator = '') {
    if (typeof node !== 'object') return String(node);
    return [node.textContent, ...node.children.map(child => content(child, separator))].join(separator);
}

module.exports = {controls, content, loadScripts, checkAsync};
