use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use minijinja::Value;
use minijinja::value::{Enumerator, Object, ObjectRepr};
use serde_json::{Map, Value as Json};

/// A view's data as a template value that converts only what the template reads, so a root view that
/// prints `page.component` doesn't convert all of the page's props, and a list of models doesn't
/// convert the fields that it doesn't show.
pub(super) struct LazyJson {
    place: Place,
    /// The values already read from an object, except for those that are as cheap to convert again.
    read: Mutex<HashMap<String, Value>>,
}

enum Place {
    Root(Arc<Map<String, Json>>),
    Key(Arc<LazyJson>, String),
    Index(Arc<LazyJson>, usize),
}

impl LazyJson {
    pub(super) fn value(data: &Arc<Map<String, Json>>) -> Value {
        Self::at(Place::Root(Arc::clone(data)))
    }

    fn at(place: Place) -> Value {
        Value::from_object(Self {
            place,
            read: Mutex::default(),
        })
    }

    fn json(&self) -> Option<&Json> {
        match &self.place {
            Place::Root(_) => None,
            Place::Key(parent, key) => parent.object()?.get(key),
            Place::Index(parent, index) => parent.array()?.get(*index),
        }
    }

    fn object(&self) -> Option<&Map<String, Json>> {
        match &self.place {
            Place::Root(data) => Some(data),
            _ => self.json()?.as_object(),
        }
    }

    fn array(&self) -> Option<&Vec<Json>> {
        self.json()?.as_array()
    }

    fn at_key(self: &Arc<Self>, key: &str) -> Option<Value> {
        let json = self.object()?.get(key)?;
        if is_cheap(json) {
            return Some(Value::from_serialize(json));
        }

        let mut read = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(value) = read.get(key) {
            return Some(value.clone());
        }
        let value = convert(json, || Place::Key(Arc::clone(self), key.to_owned()));
        read.insert(key.to_owned(), value.clone());

        Some(value)
    }

    fn at_index(self: &Arc<Self>, index: usize) -> Option<Value> {
        let json = self.array()?.get(index)?;

        Some(convert(json, || Place::Index(Arc::clone(self), index)))
    }
}

/// Whether converting the value takes no more than reading it from a cache does.
fn is_cheap(json: &Json) -> bool {
    match json {
        Json::Null | Json::Bool(_) | Json::Number(_) => true,
        Json::String(text) => text.len() <= 64,
        Json::Array(_) | Json::Object(_) => false,
    }
}

/// Leaves objects and lists of them for later. A list of plain values is converted whole, because
/// templates mostly search it or print all of it.
fn convert(json: &Json, place: impl FnOnce() -> Place) -> Value {
    let lazy = match json {
        Json::Object(_) => true,
        Json::Array(items) => items.iter().any(|item| item.is_object() || item.is_array()),
        _ => false,
    };

    if lazy {
        LazyJson::at(place())
    } else {
        Value::from_serialize(json)
    }
}

impl fmt::Debug for LazyJson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.object() {
            Some(object) => f.debug_map().entries(object).finish(),
            None => f.debug_list().entries(self.array().into_iter().flatten()).finish(),
        }
    }
}

impl Object for LazyJson {
    fn repr(self: &Arc<Self>) -> ObjectRepr {
        if self.array().is_some() {
            ObjectRepr::Seq
        } else {
            ObjectRepr::Map
        }
    }

    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        match key.as_str() {
            Some(key) => self.at_key(key),
            None => self.at_index(key.as_usize()?),
        }
    }

    fn get_value_by_str(self: &Arc<Self>, key: &str) -> Option<Value> {
        self.at_key(key)
    }

    fn enumerate(self: &Arc<Self>) -> Enumerator {
        match (self.object(), self.array()) {
            (Some(object), _) => Enumerator::Values(object.keys().map(|key| Value::from(key.as_str())).collect()),
            (None, Some(items)) => Enumerator::Seq(items.len()),
            (None, None) => Enumerator::Empty,
        }
    }
}

#[cfg(test)]
mod tests {
    use minijinja::{Environment, context};
    use serde_json::json;

    use super::*;

    fn data() -> Arc<Map<String, Json>> {
        let Json::Object(data) = json!({
            "page": {
                "component": "Welcome",
                "props": { "z": [1, 2.5, { "deep": true }], "a": null, "empty": {}, "big": u64::MAX },
            },
            "name": "<Taylor>",
            "posts": [
                { "id": 2, "title": "Second", "tags": ["a", "b"], "user": { "name": "Abigail" }, "body": "x".repeat(100) },
                { "id": 1, "title": "First", "tags": [], "user": null, "body": "" },
            ],
            "matrix": [[1, 2], [3]],
            "mixed": [1, { "a": 1 }, "text", null],
        }) else {
            unreachable!()
        };
        Arc::new(data)
    }

    #[test]
    fn templates_read_a_lazy_map_like_a_converted_one() {
        let data = data();
        let environment = Environment::new();

        for template in [
            "{{ data }}",
            "{{ data.page.component }} {{ data['name'] }} {{ data.page.props.z[2].deep }}",
            "{{ data.missing is defined }} {{ data.page.missing is defined }} {{ data[0] is defined }}",
            "{% for key, value in data.page.props|items %}{{ key }}={{ value }};{% endfor %}",
            "{% for key in data.page.props %}{{ key }};{% endfor %}",
            "{{ data.page.props|dictsort }} {{ data|length }} {{ data.page.props|list }}",
            "{{ 'page' in data }} {{ 'no' in data }} {{ data.page is mapping }} {{ data.page is iterable }}",
            "{% if data.page.props.empty %}full{% else %}empty{% endif %}",
            "{{ data.page.props == data.page.props }} {{ data.page == {'a': 1} }} {{ data.page.props.empty == {} }}",
            "{{ data.page.props.big }} {{ dict(data.page, component='Other') }}",
            "{% for post in data.posts %}{{ loop.index }}/{{ loop.length }} {{ post.title }} {{ post.user.name }};{% endfor %}",
            "{{ data.posts }} {{ data.posts|length }} {{ data.posts|tojson }} {{ data.posts is sequence }}",
            "{{ data.posts[0].id }} {{ data.posts[-1].title }} {{ data.posts[5] is defined }} {{ data.posts['0'] is defined }}",
            "{{ data.posts|first }} {{ data.posts|last }} {{ data.posts[1:] }} {{ data.posts|reverse }} {{ data.posts|list }}",
            "{{ data.posts|sort(attribute='id') }} {{ data.posts|map(attribute='title')|join(', ') }}",
            "{{ data.posts|selectattr('user') }} {{ data.posts|groupby('id') }} {{ data.posts|batch(1) }}",
            "{{ data.posts|min(attribute='id') }} {{ data.posts + data.mixed }} {{ data.posts[0] in data.posts }}",
            "{{ data.posts == data.posts }} {{ data.posts < data.matrix }} {{ data.posts[0].body }}{{ data.posts[0].body }}",
            "{{ data.matrix }} {{ data.matrix[0][1] }} {{ data.matrix|map('length') }} {{ [3] in data.matrix }}",
            "{{ data.mixed }} {{ data.mixed[1].a }} {{ data.mixed|unique }} {{ data.posts[0].tags }} {{ 'a' in data.posts[0].tags }}",
            "{% for a, b in data.matrix[:1] %}{{ a }}{{ b }}{% endfor %} {{ data.page.props.z }} {{ data|tojson(indent=2) }}",
        ] {
            let render = |data: Value| match environment.render_str(template, context! { data }) {
                Ok(text) => text,
                Err(error) => format!("{:?}: {error}", error.kind()),
            };

            assert_eq!(
                render(LazyJson::value(&data)),
                render(Value::from_serialize(&*data)),
                "{template}"
            );
        }
    }

    #[test]
    fn serializes_in_the_same_order() {
        let data = data();

        assert_eq!(
            serde_json::to_string(&LazyJson::value(&data)).unwrap(),
            serde_json::to_string(&*data).unwrap()
        );
    }

    #[test]
    fn a_value_read_twice_is_converted_once() {
        let value = LazyJson::value(&data());
        let map = value.downcast_object::<LazyJson>().unwrap();

        for _ in 0..2 {
            value.get_attr("name").unwrap();
            value.get_attr("page").unwrap();
        }

        assert_eq!(map.read.lock().unwrap().keys().collect::<Vec<_>>(), ["page"]);
    }
}
