//! Hand-written implementations of the DOM, HTML and UI Events interfaces
//! (the `*Methods` traits generated from WebIDL).

pub mod attrs;
pub mod chardata;
pub mod collections;
pub mod custom_elements;
pub mod document;
pub mod element;
pub mod events;
pub mod exception;
pub mod forms;
pub mod html;
pub(crate) mod idmap;
pub mod mutation;
pub mod mutation_observer;
pub mod names;
pub mod node;
pub mod range;
pub mod selection;
pub mod selectors;
pub mod shadow;
pub mod svg;
pub mod window;
