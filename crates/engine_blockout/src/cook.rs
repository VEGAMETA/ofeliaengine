//! Read-only results in group space. A changed input goes back to live evaluation.
use crate::{GROW, Input, UNIT, operands, to_brush};
use engine_brush::{Group, Triangles, triangles};
use engine_core::hash::content_hash128;
use engine_core::math::{DVec3, Vec3};

/// Derived-data entry kind.
pub const KIND: &str = "csg";

/// Hash the ordered group in its own space. Keep the identity independent of the
/// world's entity allocation, group placement and tint (applied at draw time).
/// Bump the prefix when evaluation, triangulation or the payload format changes.
pub fn group_key(inputs: &[Input], hosts: &[Option<usize>]) -> u128 {
    let mut bytes = b"blockout-v1".to_vec();
    for (input, host) in inputs.iter().zip(hosts) {
        let b = &input.brush;
        bytes.extend((host.map_or(u64::MAX, |h| h as u64)).to_le_bytes());
        bytes.extend([b.op as u8, b.shape as u8, u8::from(b.collides)]);
        bytes.extend(b.segments.to_le_bytes());
        for v in input
            .linear
            .into_iter()
            .chain(input.offset)
            .chain(b.size.to_array())
            .chain([b.top, b.hollow])
        {
            bytes.extend(v.to_le_bytes());
        }
        bytes.extend((b.planes.len() as u64).to_le_bytes());
        for p in &b.planes {
            bytes.extend(p.part.to_le_bytes());
            for n in p.normal {
                bytes.extend(n.to_le_bytes());
            }
            bytes.extend(p.offset.to_le_bytes());
        }
    }
    content_hash128(&bytes)
}

/// A group's geometry without the spatial index and intermediate CSG solids.
#[derive(Debug, PartialEq)]
pub struct Cooked {
    /// One mesh per input, including empty meshes. Grid units, like the live mesher.
    pub meshes: Vec<Triangles>,
    /// Convex collider pieces as face loops in metres (also used by the debug overlay).
    pub pieces: Vec<Vec<Vec<Vec3>>>,
    /// Unexpanded, visible colliding polygons in metres for navigation.
    pub surface: Vec<Vec<Vec3>>,
}

impl Cooked {
    /// Evaluate a group, including nested operands, with the live player's rules.
    pub fn evaluate(inputs: &[Input], hosts: &[Option<usize>]) -> Self {
        let mut group = Group::new();
        let own: Vec<_> = inputs
            .iter()
            .map(|i| to_brush(i, group.planes_mut()))
            .collect();
        let (brushes, _) = operands(&own, hosts, None, group.planes());
        group.rebuild(brushes);
        let mut polygons = Vec::new();
        let meshes = (0..inputs.len())
            .map(|i| {
                group.polygons_of(i, &mut polygons);
                let mut t = Triangles::default();
                triangles(
                    polygons.iter().map(|(_, p)| p),
                    group.planes(),
                    GROW,
                    UNIT,
                    &mut t,
                );
                t
            })
            .collect();
        let collides = |i: u32| {
            inputs
                .get(i as usize)
                .is_some_and(|input| input.brush.collides)
        };
        let points = |p: &engine_brush::Polygon| {
            p.corners
                .iter()
                .map(|c| (c.to_f64() * UNIT).as_vec3())
                .collect::<Vec<_>>()
        };
        let pieces = group
            .pieces()
            .filter(|(i, _)| collides(*i))
            .map(|(_, solid)| solid.faces.iter().map(|f| points(&f.polygon)).collect())
            .collect();
        let mut surface = Vec::new();
        group.for_each_polygon(|owner, p| {
            if collides(owner.brush) {
                surface.push(points(p));
            }
        });
        Self {
            meshes,
            pieces,
            surface,
        }
    }

    /// Fixed-width little endian, with the entry key covered by the checksum.
    pub fn encode(&self, key: u128) -> Vec<u8> {
        let mut out = key.to_le_bytes().to_vec();
        let count = |out: &mut Vec<u8>, n: usize| out.extend((n as u64).to_le_bytes());
        count(&mut out, self.meshes.len());
        for t in &self.meshes {
            count(&mut out, t.positions.len());
            for ((p, n), uv) in t.positions.iter().zip(&t.normals).zip(&t.uvs) {
                for f in p.to_array().into_iter().chain(n.to_array()).chain(*uv) {
                    out.extend(f.to_le_bytes());
                }
            }
            count(&mut out, t.indices.len());
            for i in &t.indices {
                out.extend(i.to_le_bytes());
            }
        }
        count(&mut out, self.pieces.len());
        for faces in self.pieces.iter().chain([&self.surface]) {
            count(&mut out, faces.len());
            for face in faces {
                count(&mut out, face.len());
                for p in face {
                    for f in p.to_array() {
                        out.extend(f.to_le_bytes());
                    }
                }
            }
        }
        let sum = content_hash128(&out);
        out.extend(sum.to_le_bytes());
        out
    }

    /// Reject mismatched or damaged records so the caller can evaluate the group live.
    pub fn decode(bytes: &[u8], key: u128, brushes: usize) -> Option<Self> {
        let (payload, sum) = bytes.split_at_checked(bytes.len().checked_sub(16)?)?;
        if content_hash128(payload).to_le_bytes() != sum {
            return None;
        }
        let mut r = Reader(payload);
        if u128::from_le_bytes(r.take()?) != key || r.count(16)? != brushes {
            return None;
        }
        let mut meshes = Vec::with_capacity(brushes);
        for _ in 0..brushes {
            let mut t = Triangles::default();
            let vertices = r.count(64)?;
            for _ in 0..vertices {
                t.positions
                    .push(DVec3::new(r.double()?, r.double()?, r.double()?));
                t.normals
                    .push(DVec3::new(r.double()?, r.double()?, r.double()?));
                t.uvs.push([r.double()?, r.double()?]);
            }
            let n = r.count(4)?;
            if !n.is_multiple_of(3) {
                return None;
            }
            for _ in 0..n {
                let i = u32::from_le_bytes(r.take()?);
                if i as usize >= vertices {
                    return None;
                }
                t.indices.push(i);
            }
            meshes.push(t);
        }
        let mut pieces = Vec::new();
        for _ in 0..r.count(8)? {
            pieces.push(r.faces()?);
        }
        let surface = r.faces()?;
        r.0.is_empty().then_some(Self {
            meshes,
            pieces,
            surface,
        })
    }
}

struct Reader<'a>(&'a [u8]);
impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, tail) = self.0.split_first_chunk::<N>()?;
        self.0 = tail;
        Some(*head)
    }
    fn count(&mut self, stride: usize) -> Option<usize> {
        let n = usize::try_from(u64::from_le_bytes(self.take()?)).ok()?;
        (n <= self.0.len() / stride).then_some(n)
    }
    fn double(&mut self) -> Option<f64> {
        let n = f64::from_le_bytes(self.take()?);
        n.is_finite().then_some(n)
    }
    fn faces(&mut self) -> Option<Vec<Vec<Vec3>>> {
        let mut faces = Vec::new();
        for _ in 0..self.count(8)? {
            let n = self.count(12)?;
            if n < 3 {
                return None;
            }
            let mut face = Vec::with_capacity(n);
            for _ in 0..n {
                let p = Vec3::new(
                    f32::from_le_bytes(self.take()?),
                    f32::from_le_bytes(self.take()?),
                    f32::from_le_bytes(self.take()?),
                );
                if !p.is_finite() {
                    return None;
                }
                face.push(p);
            }
            faces.push(face);
        }
        Some(faces)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Brush;
    #[test]
    fn a_record_is_bound_to_the_group_and_checked_before_use() {
        let mut inputs = [Input {
            brush: Brush::default(),
            linear: engine_core::math::Mat3::IDENTITY.to_cols_array(),
            offset: [0.0; 3],
        }];
        let hosts = [None];
        let id = group_key(&inputs, &hosts);
        let cooked = Cooked::evaluate(&inputs, &hosts);
        let mut bytes = cooked.encode(id);
        assert_eq!(Cooked::decode(&bytes, id, 1).as_ref(), Some(&cooked));
        assert!(Cooked::decode(&bytes, id, 2).is_none());
        assert!(Cooked::decode(&bytes[..bytes.len() - 1], id, 1).is_none());
        inputs[0].brush.tint = [0.0; 4];
        assert_eq!(group_key(&inputs, &hosts), id);
        inputs[0].brush.collides = false;
        let other = group_key(&inputs, &hosts);
        assert_ne!(other, id);
        assert!(Cooked::decode(&bytes, other, 1).is_none());
        bytes[24] ^= 1;
        assert!(Cooked::decode(&bytes, id, 1).is_none());
        // Malformed length even in a record whose checksum matches.
        bytes[24..32].copy_from_slice(&u64::MAX.to_le_bytes());
        let end = bytes.len() - 16;
        let sum = content_hash128(&bytes[..end]);
        bytes[end..].copy_from_slice(&sum.to_le_bytes());
        assert!(Cooked::decode(&bytes, id, 1).is_none());
    }
}
