use super::visualize::{notify_graph_changed, GraphRecordingInfo, GraphRecordingUpdate};
use crate::flow::definitions::*;
use crate::internal_prelude::works_everywhere::*;
use crate::{BitmapKey, Context};
use imageflow_helpers::timeywimey::precise_time_ns;
use petgraph::dot::Dot;
use petgraph::EdgeDirection;
use std::process::Command;

pub struct Engine<'a> {
    c: &'a mut Context,
    g: Graph,
    more_frames: bool,
    /// Keys already present in `c.bitmaps` before this `Engine` was created
    /// (for example, bitmaps captured by an earlier job on a reused `Context`).
    /// Never freed by this engine's per-frame cleanup or unwind guard.
    initial_bitmap_keys: Vec<BitmapKey>,
}

impl<'a> Engine<'a> {
    pub fn create(context: &'a mut Context, g: Graph) -> Engine<'a> {
        let initial_bitmap_keys =
            context.borrow_bitmaps().map(|b| b.keys().collect()).unwrap_or_default();
        Engine { c: context, g, more_frames: false, initial_bitmap_keys }
    }

    pub fn ctx(&self) -> OpCtx<'_> {
        OpCtx { c: self.c, graph: &self.g }
    }

    pub fn validate_graph(&self) -> Result<()> {
        for node_index in (0..self.g.node_count()).map(NodeIndex::new) {
            let n = self.g.node_weight(node_index).unwrap();

            let (req_edges_in, req_edges_out) = n.def.edges_required(&n.params).unwrap();

            let outbound_count =
                self.g.graph().edges_directed(node_index, EdgeDirection::Outgoing).count();

            let input_count = self
                .g
                .graph()
                .edges_directed(node_index, EdgeDirection::Incoming)
                .filter(|&e| e.weight() == &EdgeKind::Input)
                .count();

            let canvas_count = self
                .g
                .graph()
                .edges_directed(node_index, EdgeDirection::Incoming)
                .filter(|&e| e.weight() == &EdgeKind::Canvas)
                .count();

            let inputs_failed = match req_edges_in {
                EdgesIn::NoInput if input_count > 0 || canvas_count > 0 => true,
                EdgesIn::Arbitrary { canvases, inputs, .. }
                    if input_count != inputs as usize || canvas_count != canvases as usize =>
                {
                    true
                }
                EdgesIn::OneInput if input_count != 1 && canvas_count != 0 => true,
                EdgesIn::OneInputOneCanvas if input_count != 1 && canvas_count != 1 => true,
                EdgesIn::OneOptionalInput
                    if canvas_count != 0 && (input_count != 0 && input_count != 1) =>
                {
                    true
                }
                _ => false,
            };

            let result = if let Err(e) = n.def.validate_params(&n.params) {
                Err(e)
            } else if inputs_failed {
                Err(nerror!(
                    crate::ErrorKind::InvalidNodeConnections,
                    "Node type {} requires {:?}, but had {} inputs, {} canvases.",
                    n.def.name(),
                    req_edges_in,
                    input_count,
                    canvas_count
                ))
            } else if req_edges_out != EdgesOut::Any && outbound_count > 0 {
                Err(nerror!(
                    crate::ErrorKind::InvalidNodeConnections,
                    "Node type {} prohibits child nodes, but had {} outbound edges.",
                    n.def.name(),
                    outbound_count
                ))
            } else {
                Ok(())
            };
            if let Err(e) = result {
                return Err(e.with_ctx(&self.ctx(), node_index));
            }
        }
        Ok(())
    }

    pub fn execute_many(&mut self) -> Result<s::BuildPerformance> {
        let graph_copy = self.g.clone();
        let mut vec = Vec::with_capacity(1);
        loop {
            let (more, p) = self.execute()?;
            vec.push(p);
            self.free_uncaptured_frame_bitmaps();
            if !more {
                return Ok(s::BuildPerformance { frames: vec });
            } else {
                self.g = graph_copy.clone();
            }
        }
    }

    /// Eagerly free intermediate bitmaps whose producer node(s) have at least
    /// one outgoing edge and whose outgoing consumers have all completed
    /// (`result != NodeResult::None`), preserving any captured bitmap keys.
    fn free_dead_bitmaps(&mut self) {
        let mut candidates: Vec<BitmapKey> = Vec::new();
        for ix in (0..self.g.node_count()).map(NodeIndex::new) {
            if let NodeResult::Frame(key) = self.g.node_weight(ix).unwrap().result {
                if self.initial_bitmap_keys.contains(&key) || self.c.is_bitmap_key_captured(key) {
                    continue;
                }
                if !candidates.contains(&key) {
                    candidates.push(key);
                }
            }
        }
        if candidates.is_empty() {
            return;
        }

        for key in candidates {
            let mut has_any_outgoing = false;
            let mut has_pending_consumer = false;
            for ix in (0..self.g.node_count()).map(NodeIndex::new) {
                if self.g.node_weight(ix).unwrap().result == NodeResult::Frame(key) {
                    for child in self.g.graph().neighbors_directed(ix, EdgeDirection::Outgoing) {
                        has_any_outgoing = true;
                        if self.g.node_weight(child).unwrap().result == NodeResult::None {
                            has_pending_consumer = true;
                            break;
                        }
                    }
                    if has_pending_consumer {
                        break;
                    }
                }
            }
            if has_any_outgoing && !has_pending_consumer {
                if let Ok(mut bitmaps) = self.c.borrow_bitmaps_mut() {
                    bitmaps.free(key);
                }
                for ix in (0..self.g.node_count()).map(NodeIndex::new) {
                    let w = self.g.node_weight_mut(ix).unwrap();
                    if w.result == NodeResult::Frame(key) {
                        w.result = NodeResult::Consumed;
                    }
                }
            }
        }
    }

    /// Free all uncaptured bitmaps created during this engine's execution,
    /// both those referenced by `self.g` and any orphan allocations created
    /// before an error, cancellation, or panic unwind.
    fn free_uncaptured_frame_bitmaps(&mut self) {
        for ix in (0..self.g.node_count()).map(NodeIndex::new) {
            let w = self.g.node_weight_mut(ix).unwrap();
            if let NodeResult::Frame(key) = w.result
                && !self.initial_bitmap_keys.contains(&key)
                && !self.c.is_bitmap_key_captured(key)
            {
                w.result = NodeResult::Consumed;
            }
        }
        let to_free: Vec<BitmapKey> = self
            .c
            .borrow_bitmaps()
            .map(|bitmaps| {
                bitmaps
                    .keys()
                    .filter(|&k| {
                        !self.initial_bitmap_keys.contains(&k) && !self.c.is_bitmap_key_captured(k)
                    })
                    .collect()
            })
            .unwrap_or_default();
        if !to_free.is_empty()
            && let Ok(mut bitmaps) = self.c.borrow_bitmaps_mut()
        {
            for key in to_free {
                bitmaps.free(key);
            }
        }
    }

    /// This function is a legacy mess. The work duplication isn't terrible, but a cleaner
    /// implementation is definitely possible.
    ///
    /// We also don't yet implement graph-comprehensive optimizations, like reducing a no-op
    /// to copying encoded bytes.
    fn execute(&mut self) -> Result<(bool, s::FramePerformance)> {
        let start = precise_time_ns();
        self.more_frames = false;
        self.validate_graph()?;
        self.notify_graph_changed()?;

        self.request_decoder_commands()?;

        let mut passes = 0;
        loop {
            if self.graph_fully_executed() {
                break;
            }
            if self.c.stop().should_stop() {
                return Err(cancelled!("Cancelled within execute loop"));
            }

            if passes >= self.c.max_calc_flatten_execute_passes {
                {
                    self.notify_graph_complete()?;
                }
                return Err(nerror!(
                    ErrorKind::InternalError,
                    "Maximum graph passes exceeded ({}>{}). Graph:\n{:#?}",
                    passes,
                    self.c.max_calc_flatten_execute_passes,
                    self.g
                ));
            }
            self.request_decoder_commands()?;

            self.populate_dimensions_where_certain()?;
            self.notify_graph_changed()?;

            self.graph_pre_optimize_flatten()?;
            self.notify_graph_changed()?;

            self.request_decoder_commands()?;

            self.graph_pre_optimize_flatten()?;
            self.notify_graph_changed()?;

            self.request_decoder_commands()?;

            self.populate_dimensions_where_certain()?;
            self.notify_graph_changed()?;

            // graph_optimize()?;
            self.notify_graph_changed()?;

            self.populate_dimensions_where_certain()?;
            self.notify_graph_changed()?;

            self.populate_dimensions_where_certain()?;
            self.notify_graph_changed()?;

            self.validate_graph()?;

            self.graph_execute()?;
            passes += 1;

            self.notify_graph_changed()?;
        }

        self.notify_graph_complete()?;

        let mut perf: Vec<s::NodePerf> = self
            .g
            .node_weights_mut()
            .map(|n| s::NodePerf {
                wall_microseconds: (n.cost.wall_ns as f64 / 1000f64).round() as u64,
                name: n.def.name().to_owned(),
            })
            .collect();
        perf.sort_by_key(|p| p.wall_microseconds);
        perf.reverse();

        let total_node_ns = self.g.node_weights_mut().map(|n| n.cost.wall_ns).sum::<u64>();
        let total_ns = precise_time_ns().saturating_sub(start);
        let wall_microseconds = (total_ns as f64 / 1000f64).round() as u64;
        let overhead_microseconds =
            ((total_ns as i64 - total_node_ns as i64) as f64 / 1000f64).round() as i64;

        Ok((
            self.more_frames,
            s::FramePerformance { nodes: perf, wall_microseconds, overhead_microseconds },
        ))
    }

    pub fn request_decoder_commands(&mut self) -> Result<()> {
        self.notify_graph_changed()?;

        for index in 0..self.g.node_count() {
            let result = {
                let n = self.g.node_weight(NodeIndex::new(index)).unwrap();
                n.def.tell_decoder(&n.params)
            };

            let result_value = {
                let ctx = self.op_ctx_mut();
                result.map_err(|e| e.at(here!()).with_ctx_mut(&ctx, NodeIndex::new(index)))?
            };

            if let Some((io_id, commands)) = result_value {
                for c in commands {
                    self.c.tell_decoder(io_id, c.to_owned()).map_err(|e| e.at(here!()))?;
                }
            }
        }

        Ok(())
    }

    pub fn invalidate_all_graph_estimates(&mut self) -> Result<()> {
        for index in 0..self.g.node_count() {
            self.g.node_weight_mut(NodeIndex::new(index)).unwrap().frame_est = FrameEstimate::None;
        }
        Ok(())
    }

    fn assign_stable_ids(&mut self) -> Result<()> {
        // Assign stable IDs;
        for index in 0..self.g.node_count() {
            let weight = self.g.node_weight_mut(NodeIndex::new(index)).unwrap();
            if weight.stable_id < 0 {
                weight.stable_id = self.c.next_stable_node_id;
                self.c.next_stable_node_id += 1;
            }
        }
        Ok(())
    }

    fn notify_graph_changed(&mut self) -> Result<()> {
        if self.c.stop().should_stop() {
            return Err(cancelled!("Cancelled within notify_graph_changed"));
        }
        self.assign_stable_ids()?;

        let info = GraphRecordingInfo {
            debug_job_id: self.c.debug_job_id,
            record_graph_versions: self.c.graph_recording.record_graph_versions.unwrap_or(false),
            current_graph_version: self.c.next_graph_version,
            render_graph_versions: self.c.graph_recording.record_graph_versions.unwrap_or(false),
            maximum_graph_versions: 100,
        };
        let update = notify_graph_changed(self.c, &mut self.g, &info)?;
        if let Some(GraphRecordingUpdate { next_graph_version }) = update {
            self.c.next_graph_version = next_graph_version;
        }
        Ok(())
    }

    fn notify_graph_complete(&mut self) -> Result<()> {
        if self.c.next_graph_version > 0
            && self.c.graph_recording.record_graph_versions.unwrap_or(false)
        {
            let prev_filename = format!(
                "job_{}_graph_version_{}.dot",
                self.c.debug_job_id,
                self.c.next_graph_version - 1
            );

            super::visualize::render_dotfile_to_png(&prev_filename);
        }
        Ok(())
    }

    fn validate_frame_size(
        est: FrameEstimate,
        security: &imageflow_types::ExecutionSecurity,
    ) -> Result<()> {
        // Validate frame size
        let info = match est {
            FrameEstimate::Some(info) => Some(info),
            FrameEstimate::UpperBound(info) => Some(info),
            _ => None,
        };
        if let Some(frame_info) = info {
            let max_frame_size =
                security.max_frame_size.expect("Context.security.max_frame_size required");
            if max_frame_size.w.leading_zeros() == 0 || max_frame_size.h.leading_zeros() == 0 {
                return Err(nerror!(
                    ErrorKind::SizeLimitExceeded,
                    "max_frame_size values overflow an i32"
                ));
            }
            if frame_info.w > max_frame_size.w as i32 {
                return Err(nerror!(
                    ErrorKind::SizeLimitExceeded,
                    "Frame width {} exceeds max_frame_size.w {}",
                    frame_info.w,
                    max_frame_size.w
                ));
            }
            if frame_info.h > max_frame_size.h as i32 {
                return Err(nerror!(
                    ErrorKind::SizeLimitExceeded,
                    "Frame height {} exceeds max_frame_size.h {}",
                    frame_info.h,
                    max_frame_size.h
                ));
            }
            let megapixels = frame_info.w as f32 * frame_info.h as f32 / 1000000f32;
            if megapixels > max_frame_size.megapixels {
                return Err(nerror!(
                    ErrorKind::SizeLimitExceeded,
                    "Frame megapixels {} exceeds max_frame_size.megapixels {}",
                    megapixels,
                    max_frame_size.megapixels
                ));
            }
        }
        Ok(())
    }

    pub fn estimate_node(&mut self, node_id: NodeIndex) -> Result<FrameEstimate> {
        let now = precise_time_ns();
        let mut ctx = self.op_ctx_mut();

        // Invoke estimation
        // If not implemented, estimation is impossible
        let result = match ctx.weight(node_id).def.estimate(&mut ctx, node_id) {
            Err(FlowError { kind: ErrorKind::MethodNotImplemented, .. }) => {
                Ok(FrameEstimate::Impossible)
            }
            other => other,
        }
        .map_err(|e| e.at(here!()).with_ctx_mut(&ctx, node_id));

        if let Ok(v) = result {
            ctx.weight_mut(node_id).frame_est = v;

            Engine::validate_frame_size(v, ctx.c.current_security())?;
        }

        ctx.weight_mut(node_id).cost.wall_ns += precise_time_ns().saturating_sub(now);
        result
    }

    pub fn estimate_node_recursive(
        &mut self,
        node_id: NodeIndex,
        recurse_limit: i32,
    ) -> Result<FrameEstimate> {
        if recurse_limit < 0 {
            // Previously a panic
            return Err(nerror!(ErrorKind::InternalError, "Hit node estimation recursion limit"));
        }
        return_if_cancelled!(self.c);

        // If we're already done, no need
        if let FrameEstimate::Some(info) = self.g.node_weight(node_id).unwrap().frame_est {
            return Ok(FrameEstimate::Some(info));
        }

        // Otherwise let's try again
        let inputs_good = inputs_estimated(&self.g, node_id);
        if !inputs_good {
            // TODO: support UpperBound eventually; for now, use Impossible until all nodes implement
            let give_up = inputs_estimates(&self.g, node_id).iter().any(|est| {
                matches!(*est, FrameEstimate::Impossible | FrameEstimate::UpperBound(_))
            });

            // If it's possible, let's try to estimate parent nodes
            // This is problematic if we want a single call to 'fix' all Impossible nodes.
            // For nodes already populated by Impossible/UpperBound, they will have to be called directly.
            // We won't retry them recursively
            if !give_up {
                let input_indexes = self
                    .g
                    .parents(node_id)
                    .iter(&self.g)
                    .map(|(edge_ix, ix)| ix)
                    .collect::<Vec<NodeIndex>>();

                // println!("Estimating recursively {:?}", input_indexes);
                for ix in input_indexes {
                    let _ = self.estimate_node_recursive(ix, recurse_limit - 1)?;
                }
            }

            if give_up || !inputs_estimated(&self.g, node_id) {
                self.g.node_weight_mut(node_id).unwrap().frame_est = FrameEstimate::Impossible;
                return Ok(FrameEstimate::Impossible);
            }
        }
        // Should be good on inputs here
        match self.estimate_node(node_id) {
            Ok(FrameEstimate::None) => {
                panic!("Node estimation misbehaved on {}. Cannot leave FrameEstimate::None, must chose an alternative",
                       self.g.node_weight(node_id).unwrap().def.name());
            }
            Ok(FrameEstimate::InvalidateGraph) => {
                self.invalidate_all_graph_estimates()?;

                // Restore this one nodes' estimate
                self.g.node_weight_mut(node_id).unwrap().frame_est = FrameEstimate::InvalidateGraph;

                self.estimate_node_recursive(node_id, recurse_limit - 1)
            }
            other => other,
        }
    }

    pub fn populate_dimensions_where_certain(&mut self) -> Result<()> {
        for ix in 0..self.g.node_count() {
            // If any node returns FrameEstimate::Impossible, we might as well move on to execution pass.
            let _ = self.estimate_node_recursive(NodeIndex::new(ix), 100)?;
        }

        Ok(())
    }

    // invoke_estimated_or_non_estimable_nodes
    fn graph_pre_optimize_flatten(&mut self) -> Result<()> {
        // Just find all nodes that offer the given function and whose parents are completed
        // Try to estimate if not already complete
        // TODO: support other values for FrameEstimate
        // TODO: Compare Node value; should differ afterwards
        loop {
            let mut next = None;
            for ix in 0..(self.g.node_count()) {
                let nix = NodeIndex::new(ix);
                let def = self.g.node_weight(nix).unwrap().def;
                if def.can_expand() && self.parents_complete(nix) {
                    if let FrameEstimate::Some(_) = self.g.node_weight(nix).unwrap().frame_est {
                    } else {
                        //Try estimation one last time if it didn't happen yet
                        let _ =
                            self.estimate_node_recursive(nix, 100).map_err(|e| e.at(here!()))?;
                    }
                    next = Some((nix, def));
                    break;
                }
            }
            match next {
                None => return Ok(()),
                Some((next_ix, def)) => {
                    let more_frames = {
                        let mut ctx = self.op_ctx_mut();
                        def.expand(&mut ctx, next_ix)
                            .map_err(|e| e.with_ctx_mut(&ctx, next_ix).at(here!()))?;
                        ctx.more_frames.get()
                    };
                    self.more_frames = self.more_frames || more_frames;
                }
            }
        }
    }

    fn parents_complete(&self, ix: NodeIndex) -> bool {
        self.g.parents(ix).iter(&self.g).all(|(ex, parent_ix)| {
            self.g.node_weight(parent_ix).unwrap().result != NodeResult::None
        })
    }
    fn parents_estimated(&self, ix: NodeIndex) -> bool {
        self.g.parents(ix).iter(&self.g).all(|(_ex, parent_ix)| {
            matches!(self.g.node_weight(parent_ix).unwrap().frame_est, FrameEstimate::Some(_))
        })
    }

    pub fn graph_execute(&mut self) -> Result<()> {
        // Find nodes with fn_execute, which also have been estimated, and whose parents are complete
        // AND who are not already complete
        loop {
            let mut next = None;
            for ix in 0..(self.g.node_count()) {
                let index = NodeIndex::new(ix);
                let def = self.g.node_weight(index).unwrap().def;
                if def.can_execute() {
                    if self.g.node_weight(index).unwrap().result == NodeResult::None
                        && self.parents_complete(index)
                    {
                        if self.g.node_weight(index).unwrap().frame_est.is_none() {
                            let _ = self
                                .estimate_node_recursive(index, 100)
                                .map_err(|e| e.at(here!()))?;
                        }
                        next = Some((index, def));
                        break;
                    }
                } else if !def.can_expand() {
                    return Err(nerror!(
                        crate::ErrorKind::MethodNotImplemented,
                        "Nodes must can_execute() or can_expand(). {:?} does neither",
                        def
                    ));
                }
            }
            return_if_cancelled!(self.c);
            match next {
                None => return Ok(()),
                Some((next_ix, def)) => {
                    let more_frames = {
                        let now = precise_time_ns();
                        let mut ctx = self.op_ctx_mut();
                        let result = def
                            .execute(&mut ctx, next_ix)
                            .map_err(|e| e.with_ctx_mut(&ctx, next_ix).at(here!()))?;

                        if result == NodeResult::None {
                            return Err(nerror!(
                                crate::ErrorKind::InvalidOperation,
                                "Node {} execution returned {:?}",
                                def.name(),
                                result
                            ));
                        } else {
                            // Force update the estimate to match reality
                            if let NodeResult::Frame(bitmap_key) = result {
                                let bitmap_frame_info = ctx
                                    .c
                                    .borrow_bitmaps()
                                    .map_err(|e| e.at(here!()))?
                                    .try_borrow_mut(bitmap_key)
                                    .map_err(|e| e.at(here!()))?
                                    .frame_info();

                                ctx.weight_mut(next_ix).frame_est =
                                    FrameEstimate::Some(bitmap_frame_info);
                            }
                            ctx.weight_mut(next_ix).result = result;
                        }
                        ctx.weight_mut(next_ix).cost.wall_ns +=
                            precise_time_ns().saturating_sub(now);
                        ctx.more_frames.get()
                    };

                    self.more_frames = self.more_frames || more_frames;

                    if self.c.graph_recording.record_frame_images.unwrap_or(false)
                        && let NodeResult::Frame(bitmap_key) =
                            self.g.node_weight(next_ix).unwrap().result
                    {
                        let path = format!(
                            "node_frames/job_{}_node_{}.png",
                            self.c.debug_job_id,
                            self.g.node_weight(next_ix).unwrap().stable_id
                        );
                        let _ = std::fs::create_dir("node_frames");

                        let bitmaps = self.c.borrow_bitmaps().map_err(|e| e.at(here!()))?;
                        let mut bitmap =
                            bitmaps.try_borrow_mut(bitmap_key).map_err(|e| e.at(here!()))?;

                        crate::codecs::write_png(&path, &mut bitmap.get_window_u8().unwrap())
                            .map_err(|e| e.at(here!()))?;
                    }

                    self.free_dead_bitmaps();
                }
            }
        }
    }
    fn op_ctx_mut(&mut self) -> OpCtxMut<'_> {
        OpCtxMut { c: self.c, graph: &mut self.g, more_frames: Cell::new(false) }
    }

    fn graph_fully_executed(&self) -> bool {
        for node in self.g.raw_nodes() {
            if node.weight.result == NodeResult::None {
                return false;
            }
        }
        true
    }

    pub fn last_graph(&self) -> &Graph {
        &self.g
    }

    pub fn collect_encode_results(&self) -> Vec<s::EncodeResult> {
        let mut encodes = Vec::new();
        for node in self.g.raw_nodes() {
            if let crate::flow::definitions::NodeResult::Encoded(ref r) = node.weight.result {
                encodes.push((*r).clone());
            }
        }
        encodes
    }

    pub fn collect_augmented_encode_results(
        &mut self,
        io: &[s::IoObject],
    ) -> Result<Vec<s::EncodeResult>> {
        let encodes = self.collect_encode_results();
        augment_encode_results(self.c, encodes, io)
    }
}

impl Drop for Engine<'_> {
    fn drop(&mut self) {
        // RAII unwind guard: ensure intermediate or per-frame bitmaps are freed
        // even when `execute_many` exits early via error, cancellation, or a
        // caught panic on a reused `Context`.
        self.free_uncaptured_frame_bitmaps();
    }
}

pub(crate) fn augment_encode_results(
    c: &mut Context,
    encodes: Vec<s::EncodeResult>,
    io: &[s::IoObject],
) -> Result<Vec<s::EncodeResult>> {
    encodes
        .into_iter()
        .map(|r: s::EncodeResult| {
            if r.bytes == s::ResultBytes::Elsewhere {
                let obj: &s::IoObject =
                    io.iter().find(|obj| obj.io_id == r.io_id).ok_or_else(|| {
                        nerror!(
                            ErrorKind::IoIdNotFound,
                            "Encoded io_id {} missing from job io list",
                            r.io_id
                        )
                    })?;
                let bytes = match obj.io {
                    s::IoEnum::Filename(ref str) => s::ResultBytes::PhysicalFile(str.to_owned()),
                    s::IoEnum::OutputBase64 => {
                        let bytes = c.take_output_buffer(r.io_id).map_err(|e| e.at(here!()))?;
                        use base64::Engine;
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        s::ResultBytes::Base64(b64)
                    }
                    _ => s::ResultBytes::Elsewhere,
                };
                Ok(s::EncodeResult { bytes, ..r })
            } else {
                Ok(r)
            }
        })
        .collect()
}
impl<'a> OpCtxMut<'a> {
    pub fn graph_to_str(&mut self) -> Result<String> {
        let mut vec = Vec::new();
        super::visualize::print_graph(self.c, &mut vec, self.graph, None).unwrap();
        Ok(String::from_utf8(vec).unwrap())
    }
}

use crate::flow::definitions::NodeResult::Frame;
use petgraph::visit::Walker;

pub fn flow_node_has_dimensions(g: &Graph, node_id: NodeIndex) -> bool {
    g.node_weight(node_id)
        .map(|node| matches!(node.frame_est, FrameEstimate::Some(_)))
        .unwrap_or(false)
}

pub fn inputs_estimated(g: &Graph, node_id: NodeIndex) -> bool {
    inputs_estimates(g, node_id).iter().all(|est| matches!(*est, FrameEstimate::Some(_)))
}

// -> impl Iterator<Item = FrameEstimate> caused compiler panic

pub fn inputs_estimates(g: &Graph, node_id: NodeIndex) -> Vec<FrameEstimate> {
    g.parents(node_id)
        .iter(g)
        .filter_map(|(_, node_index)| g.node_weight(node_index).map(|w| w.frame_est))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graphics::bitmaps::{BitmapCompositing, ColorSpace, PixelLayout};
    use std::panic::{catch_unwind, AssertUnwindSafe};

    #[test]
    fn engine_drop_frees_uncaptured_bitmaps_on_panic_unwind() {
        let mut ctx = Context::create().unwrap();

        // Pre-existing bitmap captured before the panicking run must survive.
        let pre_existing = ctx
            .borrow_bitmaps_mut()
            .unwrap()
            .create_bitmap_u8(
                8,
                8,
                PixelLayout::RGBA,
                false,
                true,
                ColorSpace::StandardRGB,
                BitmapCompositing::ReplaceSelf,
            )
            .unwrap();
        ctx.insert_captured_bitmap_key(1, pre_existing);

        let unwound = catch_unwind(AssertUnwindSafe(|| {
            let engine = Engine::create(&mut ctx, Graph::new());
            let _temp = engine
                .ctx()
                .c
                .borrow_bitmaps_mut()
                .unwrap()
                .create_bitmap_u8(
                    16,
                    16,
                    PixelLayout::RGBA,
                    false,
                    true,
                    ColorSpace::StandardRGB,
                    BitmapCompositing::ReplaceSelf,
                )
                .unwrap();
            assert_eq!(engine.ctx().c.borrow_bitmaps().unwrap().len(), 2);
            panic!("simulated mid-frame panic");
        }));
        assert!(unwound.is_err());

        // Only the pre-existing captured bitmap should remain on the reused Context.
        let bitmaps = ctx.borrow_bitmaps().unwrap();
        assert_eq!(bitmaps.len(), 1);
        assert!(bitmaps.get(pre_existing).is_some());
    }
}
