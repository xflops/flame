/*
Copyright 2023 The Flame Authors.
Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at
    http://www.apache.org/licenses/LICENSE-2.0
Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
*/

pub mod flame {
    pub mod v1 {
        tonic::include_proto!("flame.v1");
    }
}

/// Pinned upstream Container Storage Interface protocol, independent of Flame's API.
pub mod csi {
    pub mod v1 {
        tonic::include_proto!("csi.v1");
    }
}

#[cfg(test)]
mod volume_tests {
    use super::flame::v1::*;
    use prost::Message;
    use std::collections::HashMap;

    #[test]
    fn session_volume_maps_preserve_names_paths_and_read_only() {
        let volumes = HashMap::from([(
            "datasets".to_string(),
            VolumeMount {
                mount_path: "/data".to_string(),
                read_only: true,
            },
        )]);
        let spec = SessionSpec {
            volumes: volumes.clone(),
            ..Default::default()
        };
        assert_eq!(
            SessionSpec::decode(spec.encode_to_vec().as_slice())
                .unwrap()
                .volumes,
            volumes
        );
        let sources = HashMap::from([(
            "datasets".to_string(),
            "/var/flame/published/data".to_string(),
        )]);
        let context = SessionContext {
            volumes: volumes.clone(),
            volume_sources: sources.clone(),
            ..Default::default()
        };
        let decoded = SessionContext::decode(context.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded.volumes, volumes);
        assert_eq!(decoded.volume_sources, sources);
    }

    #[test]
    fn legacy_session_messages_default_to_no_volumes() {
        let legacy = [0x12, 0x03, b'a', b'p', b'p'];
        let spec = SessionSpec::decode(legacy.as_slice()).unwrap();
        assert_eq!(spec.application, "app");
        assert!(spec.volumes.is_empty());
        let context = SessionContext::decode(&[][..]).unwrap();
        assert!(context.volumes.is_empty());
        assert!(context.volume_sources.is_empty());
    }

    #[test]
    fn file_header_has_the_same_wire_shape_for_put_and_get() {
        let header = VolumeFileHeader {
            volume_name: "v".to_string(),
            path: "f".to_string(),
            size: 3,
            sha256: vec![7; 32],
        };
        let mut expected = vec![0x0a, 1, b'v', 0x12, 1, b'f', 0x18, 3, 0x22, 32];
        expected.extend([7; 32]);
        assert_eq!(header.encode_to_vec(), expected);
        let put = PutFileRequest {
            payload: Some(put_file_request::Payload::Header(header.clone())),
            overwrite: false,
        };
        let get = GetFileResponse {
            payload: Some(get_file_response::Payload::Header(header)),
        };
        assert_eq!(put.encode_to_vec(), get.encode_to_vec());
    }
}
