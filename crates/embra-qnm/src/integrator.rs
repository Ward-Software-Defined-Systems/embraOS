//! `f64` implicit-midpoint Poisson/symplectic integrator, Newton-orthogonal Casimir leaf
//! projection, effective Hamiltonians, and pre-projection boundary stress probes.

use nalgebra::{DMatrix, DVector};
use serde::{Deserialize, Serialize};

use crate::{GraphPoissonAlgebra, LiePoissonManifold, QnmError, STRESS_GRAD_EPS};

/// Differentiable scalar Hamiltonian $H: \mathbb{R}^d \to \mathbb{R}$ driving a Lie–Poisson flow
/// $\dot{x} = J(x) \nabla_x H(x)$.
pub trait Hamiltonian: Send + Sync {
    /// Evaluates scalar energy $H(x)$.
    fn value(&self, x: &DVector<f64>) -> f64;

    /// Evaluates analytic gradient $\nabla_x H(x)$.
    fn grad(&self, x: &DVector<f64>) -> DVector<f64>;
}

/// Quadratic + linear event/base Hamiltonian $H_\sigma(x) = a^\top x + \frac{1}{2} x^\top A x$
/// (`graph_poisson.py::Symbol`, covering `H_0`, `kick`, `quad`, `edge_quad`, and lifted letters).
#[derive(Debug, Clone)]
pub struct QuadraticSymbolHamiltonian {
    linear: Option<DVector<f64>>,
    quad_sym: Option<DMatrix<f64>>,
    quad_diag: Option<DVector<f64>>,
}

impl QuadraticSymbolHamiltonian {
    /// Pure diagonal quadratic Hamiltonian $H(x) = \frac{1}{2} \sum_i m_i x_i^2$ (e.g. $H_0$).
    pub fn from_diagonal(diag: DVector<f64>) -> Self {
        Self {
            linear: None,
            quad_sym: None,
            quad_diag: Some(diag),
        }
    }

    /// Pure linear drift / kick Hamiltonian $H(x) = a^\top x$.
    pub fn kick(a: DVector<f64>) -> Self {
        Self {
            linear: Some(a),
            quad_sym: None,
            quad_diag: None,
        }
    }

    /// Pure quadratic Hamiltonian $H(x) = \frac{1}{2} x^\top A_{\text{sym}} x$ (symmetrized at construction).
    pub fn quad(a_mat: &DMatrix<f64>) -> Self {
        let sym = 0.5 * (a_mat + a_mat.transpose());
        Self {
            linear: None,
            quad_sym: Some(sym),
            quad_diag: None,
        }
    }

    /// Cross-coupling quadratic event $H(p) = \text{amp} \cdot p_u p_v$ on edge `(u, v)`.
    pub fn edge_quad(dim: usize, u: usize, v: usize, amp: f64) -> Self {
        let mut mat = DMatrix::zeros(dim, dim);
        mat[(u, v)] = amp;
        mat[(v, u)] = amp;
        Self {
            linear: None,
            quad_sym: Some(mat),
            quad_diag: None,
        }
    }

    /// General linear + quadratic blend $H(x) = a^\top x + \frac{1}{2} x^\top A_{\text{sym}} x$.
    pub fn blend(linear: Option<DVector<f64>>, quad: Option<DMatrix<f64>>) -> Self {
        let quad_sym = quad.map(|m| 0.5 * (&m + m.transpose()));
        Self {
            linear,
            quad_sym,
            quad_diag: None,
        }
    }
}

impl Hamiltonian for QuadraticSymbolHamiltonian {
    fn value(&self, x: &DVector<f64>) -> f64 {
        let mut acc = 0.0;
        if let Some(a) = &self.linear {
            acc += x.dot(a);
        }
        if let Some(d) = &self.quad_diag {
            acc += 0.5
                * x.iter()
                    .zip(d.iter())
                    .map(|(&xi, &di)| xi * xi * di)
                    .sum::<f64>();
        }
        if let Some(mat) = &self.quad_sym {
            acc += 0.5 * x.dot(&(mat * x));
        }
        acc
    }

    fn grad(&self, x: &DVector<f64>) -> DVector<f64> {
        let mut g = DVector::zeros(x.len());
        if let Some(a) = &self.linear {
            g += a;
        }
        if let Some(d) = &self.quad_diag {
            g += x.component_mul(d);
        }
        if let Some(mat) = &self.quad_sym {
            g += mat * x;
        }
        g
    }
}

/// Pure-Rust `f64` 2-hidden-layer `tanh` + `softplus` MLP potential
/// $U_\theta(p) = \text{softplus}(W_3 \tanh(W_2 \tanh(W_1 p + b_1) + b_2) + b_3) \ge 0$,
/// matching `learned_self.py::FrozenSelf` analytically (`gradient-by-construction`).
#[derive(Debug, Clone)]
pub struct FrozenMlpPotential {
    w1: DMatrix<f64>,
    b1: DVector<f64>,
    w2: DMatrix<f64>,
    b2: DVector<f64>,
    w3: DVector<f64>,
    b3: f64,
}

impl FrozenMlpPotential {
    pub fn new(
        w1: DMatrix<f64>,
        b1: DVector<f64>,
        w2: DMatrix<f64>,
        b2: DVector<f64>,
        w3: DVector<f64>,
        b3: f64,
    ) -> Result<Self, QnmError> {
        let h1 = w1.nrows();
        let h2 = w2.nrows();
        if b1.len() != h1 {
            return Err(QnmError::DimensionMismatch {
                expected: h1,
                actual: b1.len(),
                context: "FrozenMlpPotential b1",
            });
        }
        if w2.ncols() != h1 {
            return Err(QnmError::DimensionMismatch {
                expected: h1,
                actual: w2.ncols(),
                context: "FrozenMlpPotential w2.ncols",
            });
        }
        if b2.len() != h2 || w3.len() != h2 {
            return Err(QnmError::DimensionMismatch {
                expected: h2,
                actual: b2.len(),
                context: "FrozenMlpPotential b2/w3",
            });
        }
        Ok(Self {
            w1,
            b1,
            w2,
            b2,
            w3,
            b3,
        })
    }

    pub fn input_dim(&self) -> usize {
        self.w1.ncols()
    }

    fn forward_activations(&self, p: &DVector<f64>) -> (DVector<f64>, DVector<f64>, f64) {
        let h1 = (&self.w1 * p + &self.b1).map(f64::tanh);
        let h2 = (&self.w2 * &h1 + &self.b2).map(f64::tanh);
        let z3 = self.w3.dot(&h2) + self.b3;
        (h1, h2, z3)
    }
}

/// Numerically stable `softplus(z) = log(1 + exp(z))` matching `np.logaddexp(0.0, z)`.
fn softplus(z: f64) -> f64 {
    if z > 0.0 {
        z + (-z).exp().ln_1p()
    } else {
        z.exp().ln_1p()
    }
}

/// Numerically stable logistic sigmoid `1 / (1 + exp(-z))`.
fn sigmoid(z: f64) -> f64 {
    if z >= 0.0 {
        1.0 / (1.0 + (-z).exp())
    } else {
        let ez = z.exp();
        ez / (1.0 + ez)
    }
}

impl Hamiltonian for FrozenMlpPotential {
    fn value(&self, x: &DVector<f64>) -> f64 {
        let (_, _, z3) = self.forward_activations(x);
        softplus(z3)
    }

    fn grad(&self, x: &DVector<f64>) -> DVector<f64> {
        let (h1, h2, z3) = self.forward_activations(x);
        let sig = sigmoid(z3);
        let u2 = DVector::from_iterator(
            h2.len(),
            h2.iter()
                .zip(self.w3.iter())
                .map(|(&h2i, &w3i)| (1.0 - h2i * h2i) * w3i),
        );
        let w2_t_u2 = self.w2.tr_mul(&u2);
        let u1 = DVector::from_iterator(
            h1.len(),
            w2_t_u2
                .iter()
                .zip(h1.iter())
                .map(|(&wi, &h1i)| wi * (1.0 - h1i * h1i)),
        );
        sig * self.w1.tr_mul(&u1)
    }
}

/// Effective driven Hamiltonian (`QNM-BRIDGE-SPEC.md` §3.3.3 & `learned_self.py::FrozenSelf`):
/// $$H_{\text{eff}}(x; \xi_t) = \frac{\varepsilon_0}{2} x^\top M_{\text{seal}} x + U_\theta(x) + x^\top \xi_t + s_\sigma H_\sigma(x)$$
pub struct EffectiveHamiltonian<'a> {
    m_seal_diag: DVector<f64>,
    eps0: f64,
    potential: Option<&'a dyn Hamiltonian>,
    impulse_lift: Option<DVector<f64>>,
    event_symbol: Option<(&'a dyn Hamiltonian, f64)>,
}

impl<'a> EffectiveHamiltonian<'a> {
    /// Construct a baseline Hamiltonian $\frac{\varepsilon_0}{2} x^\top M_{\text{seal}} x$
    /// (use `eps0 = 1.0` for full baseline metric $M_{\text{seal}}$, or `eps0 = 0.1` for `FrozenSelf`).
    pub fn new(m_seal_diag: DVector<f64>, eps0: f64) -> Self {
        Self {
            m_seal_diag,
            eps0,
            potential: None,
            impulse_lift: None,
            event_symbol: None,
        }
    }

    pub fn with_potential(mut self, potential: &'a dyn Hamiltonian) -> Self {
        self.potential = Some(potential);
        self
    }

    pub fn with_impulse_lift(mut self, xi: DVector<f64>) -> Self {
        self.impulse_lift = Some(xi);
        self
    }

    pub fn with_scaled_event(mut self, symbol: &'a dyn Hamiltonian, scale: f64) -> Self {
        self.event_symbol = Some((symbol, scale));
        self
    }
}

impl Hamiltonian for EffectiveHamiltonian<'_> {
    fn value(&self, x: &DVector<f64>) -> f64 {
        let mut h = 0.5
            * self.eps0
            * x.iter()
                .zip(self.m_seal_diag.iter())
                .map(|(&xi, &mi)| xi * xi * mi)
                .sum::<f64>();
        if let Some(u) = self.potential {
            h += u.value(x);
        }
        if let Some(xi) = &self.impulse_lift {
            h += x.dot(xi);
        }
        if let Some((sym, scale)) = self.event_symbol {
            h += scale * sym.value(x);
        }
        h
    }

    fn grad(&self, x: &DVector<f64>) -> DVector<f64> {
        let mut g = self.eps0 * x.component_mul(&self.m_seal_diag);
        if let Some(u) = self.potential {
            g += u.grad(x);
        }
        if let Some(xi) = &self.impulse_lift {
            g += xi;
        }
        if let Some((sym, scale)) = self.event_symbol {
            g += scale * sym.grad(x);
        }
        g
    }
}

/// Solver parameters for [`MidpointIntegrator`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MidpointConfig {
    /// Maximum fixed-point iterations (`64` for Python `golden_v1` parity, `16` for hot-path actor).
    pub max_iter: usize,
    /// $\ell_\infty$ fixed-point residual tolerance $\|F(x^{(k)})\|_\infty \le \text{tol}$.
    pub tol: f64,
    /// Fixed-point relaxation factor $\alpha \in (0, 1]$ (`1.0` = undamped Picard iteration).
    pub damping: f64,
    /// Enable finite-difference damped-Newton fallback if Picard iteration stalls.
    pub newton_fallback: bool,
    /// Maximum Newton fallback steps when `newton_fallback` is enabled.
    pub max_newton_iter: usize,
    /// Optional Casimir drift threshold $|\psi(x_{t+1}) - \psi_0|$ above which one orthogonal
    /// Newton projection step is applied (`Some(1e-9)` on the hot path; `None` for raw parity).
    pub leaf_projection_threshold: Option<f64>,
}

impl MidpointConfig {
    /// Exact match to `embraOS-QNM-Core` `MidpointStepper` (`MIDPOINT_TOL = 1e-13`, `MIDPOINT_MAX_ITER = 64`).
    pub const fn golden_parity() -> Self {
        Self {
            max_iter: 64,
            tol: 1e-13,
            damping: 1.0,
            newton_fallback: false,
            max_newton_iter: 0,
            leaf_projection_threshold: None,
        }
    }

    /// Hot-path actor & Invariant Gate configuration (`QNM-BRIDGE-SPEC.md` §3.3.4 & §3.4):
    /// `k_max = 16` (calibrated for 480+ unweighted generators where Picard contraction
    /// $\rho \approx 0.10$ requires ~10–12 iterations to reach `1e-12`), `tol = 1e-12`, and
    /// Newton-orthogonal leaf projection at `1e-9`.
    pub const fn hot_path() -> Self {
        Self {
            max_iter: 16,
            tol: 1e-12,
            damping: 1.0,
            newton_fallback: false,
            max_newton_iter: 0,
            leaf_projection_threshold: Some(1e-9),
        }
    }

    /// Stiff-potential configuration enabling damped-Newton fallback after `max_iter` Picard steps.
    pub const fn hot_path_with_newton() -> Self {
        Self {
            max_iter: 16,
            tol: 1e-12,
            damping: 1.0,
            newton_fallback: true,
            max_newton_iter: 6,
            leaf_projection_threshold: Some(1e-9),
        }
    }
}

impl Default for MidpointConfig {
    fn default() -> Self {
        Self::hot_path()
    }
}

/// Diagnostics and updated state returned by one [`MidpointIntegrator`] step.
#[derive(Debug, Clone)]
pub struct StepOutcome {
    pub next_state: DVector<f64>,
    pub iterations: usize,
    pub initial_residual: f64,
    pub residual: f64,
    pub used_newton_fallback: bool,
    pub projected_leaf: bool,
    pub psi_residual: f64,
}

/// Implicit-midpoint symplectic / Poisson integrator on `f64` state vectors.
#[derive(Debug, Clone, Copy, Default)]
pub struct MidpointIntegrator {
    config: MidpointConfig,
}

impl MidpointIntegrator {
    pub const fn new(config: MidpointConfig) -> Self {
        Self { config }
    }

    pub const fn config(&self) -> &MidpointConfig {
        &self.config
    }

    /// Advance `x_t` by `dt` on a general [`LiePoissonManifold`] (optionally projecting back to
    /// `psi_target` if $|\psi(x_{t+1}) - \psi_0|$ exceeds `leaf_projection_threshold`).
    pub fn step_manifold(
        &self,
        manifold: &dyn LiePoissonManifold,
        hamiltonian: &dyn Hamiltonian,
        x_t: &DVector<f64>,
        dt: f64,
        psi_target: Option<f64>,
    ) -> Result<StepOutcome, QnmError> {
        if x_t.len() != manifold.dim() {
            return Err(QnmError::DimensionMismatch {
                expected: manifold.dim(),
                actual: x_t.len(),
                context: "step_manifold x_t",
            });
        }
        if !x_t.iter().all(|v| v.is_finite()) {
            return Err(QnmError::NonFiniteState("input x_t"));
        }

        let rhs = |x_cand: &DVector<f64>| -> DVector<f64> {
            let mid = 0.5 * (x_t + x_cand);
            let g = hamiltonian.grad(&mid);
            x_t + dt * manifold.poisson_apply(&mid, &g)
        };

        let (mut next, iterations, initial_residual, residual, used_newton) =
            self.solve_fixed_point(x_t, &rhs)?;

        let psi_0 = psi_target.unwrap_or_else(|| manifold.casimir(x_t));
        let mut psi_res = (manifold.casimir(&next) - psi_0).abs();
        let mut projected = false;
        if let Some(thresh) = self.config.leaf_projection_threshold
            && psi_res > thresh
        {
            next = project_manifold_leaf(manifold, &next, psi_0);
            psi_res = (manifold.casimir(&next) - psi_0).abs();
            projected = true;
        }

        Ok(StepOutcome {
            next_state: next,
            iterations,
            initial_residual,
            residual,
            used_newton_fallback: used_newton,
            projected_leaf: projected,
            psi_residual: psi_res,
        })
    }

    /// Advance arena vertex state `p_t` by `dt` on a sealed [`GraphPoissonAlgebra`] leaf
    /// (`w_seal` is read-only and never mutated; if `alg.vertex_casimir_dim() > 0` and
    /// `leaf_projection_threshold` trips, applies exact multi-Casimir orthogonal projection
    /// back to `psi_ker_0`).
    pub fn step_graph(
        &self,
        alg: &GraphPoissonAlgebra,
        hamiltonian: &dyn Hamiltonian,
        p_t: &DVector<f64>,
        dt: f64,
        psi_ker_target: Option<&DVector<f64>>,
    ) -> Result<StepOutcome, QnmError> {
        if p_t.len() != alg.vertex_dim() {
            return Err(QnmError::DimensionMismatch {
                expected: alg.vertex_dim(),
                actual: p_t.len(),
                context: "step_graph p_t",
            });
        }
        if !p_t.iter().all(|v| v.is_finite()) {
            return Err(QnmError::NonFiniteState("input p_t"));
        }

        let rhs = |p_cand: &DVector<f64>| -> DVector<f64> {
            let mid = 0.5 * (p_t + p_cand);
            let g = hamiltonian.grad(&mid);
            p_t + dt * alg.apply_j_seal_sparse(&g)
        };

        let (mut next, iterations, initial_residual, residual, used_newton) =
            self.solve_fixed_point(p_t, &rhs)?;

        let mut projected = false;
        let mut psi_res = 0.0;
        if alg.vertex_casimir_dim() > 0 {
            let owned_target;
            let target = match psi_ker_target {
                Some(t) => t,
                None => {
                    owned_target = alg.vertex_casimir_coords(p_t);
                    &owned_target
                }
            };
            let current = alg.vertex_casimir_coords(&next);
            psi_res = (&current - target).amax();
            if let Some(thresh) = self.config.leaf_projection_threshold
                && psi_res > thresh
            {
                next = project_coalgebra_vertex_leaf(alg, &next, target)?;
                psi_res = (alg.vertex_casimir_coords(&next) - target).amax();
                projected = true;
            }
        }

        Ok(StepOutcome {
            next_state: next,
            iterations,
            initial_residual,
            residual,
            used_newton_fallback: used_newton,
            projected_leaf: projected,
            psi_residual: psi_res,
        })
    }

    fn solve_fixed_point<F>(
        &self,
        x_0: &DVector<f64>,
        rhs: &F,
    ) -> Result<(DVector<f64>, usize, f64, f64, bool), QnmError>
    where
        F: Fn(&DVector<f64>) -> DVector<f64>,
    {
        let mut x = x_0.clone();
        let alpha = self.config.damping.clamp(1e-3, 1.0);
        let mut initial_res = 0.0_f64;
        let mut last_res = f64::INFINITY;

        for it in 1..=self.config.max_iter {
            let x_raw = rhs(&x);
            if !x_raw.iter().all(|v| v.is_finite()) {
                return Err(QnmError::NonFiniteState("midpoint Picard iterate"));
            }
            // Measure true fixed-point residual ||rhs(x) - x||_inf before damping.
            let res = (&x_raw - &x).amax();
            if it == 1 {
                initial_res = res;
            }
            let x_next = if (alpha - 1.0).abs() < f64::EPSILON {
                x_raw
            } else {
                (1.0 - alpha) * &x + alpha * x_raw
            };
            if res <= self.config.tol {
                return Ok((x_next, it, initial_res, res, false));
            }
            x = x_next;
            last_res = res;
        }

        if self.config.newton_fallback && self.config.max_newton_iter > 0 {
            return self.solve_damped_newton(x, rhs, initial_res, last_res);
        }

        Err(QnmError::MidpointNonConvergence {
            max_iter: self.config.max_iter,
            initial_residual: initial_res,
            residual: last_res,
            tol: self.config.tol,
        })
    }

    fn solve_damped_newton<F>(
        &self,
        mut x: DVector<f64>,
        rhs: &F,
        initial_res: f64,
        mut last_res: f64,
    ) -> Result<(DVector<f64>, usize, f64, f64, bool), QnmError>
    where
        F: Fn(&DVector<f64>) -> DVector<f64>,
    {
        let d = x.len();
        let fd_eps = 1e-7;
        for nit in 1..=self.config.max_newton_iter {
            // Solve F(x) = x - rhs(x) = 0.
            let fx = &x - rhs(&x);
            let res = fx.amax();
            if res <= self.config.tol {
                return Ok((x, self.config.max_iter + nit - 1, initial_res, res, true));
            }
            let mut jac = DMatrix::identity(d, d);
            for col in 0..d {
                let step = fd_eps * (1.0 + x[col].abs());
                let mut x_plus = x.clone();
                x_plus[col] += step;
                let f_plus = &x_plus - rhs(&x_plus);
                let df = (f_plus - &fx) / step;
                jac.set_column(col, &df);
            }
            let Some(delta) = jac.lu().solve(&(-&fx)) else {
                break;
            };
            // Backtracking line search on ||F(x + step * delta)||_inf.
            let mut step_scale = 1.0;
            let mut accepted = None;
            for _ in 0..8 {
                let cand = &x + step_scale * &delta;
                if cand.iter().all(|v| v.is_finite()) {
                    let cand_res = (&cand - rhs(&cand)).amax();
                    if cand_res < res {
                        accepted = Some((cand, cand_res));
                        break;
                    }
                }
                step_scale *= 0.5;
            }
            match accepted {
                Some((cand, cand_res)) => {
                    x = cand;
                    last_res = cand_res;
                    if cand_res <= self.config.tol {
                        return Ok((x, self.config.max_iter + nit, initial_res, cand_res, true));
                    }
                }
                None => break,
            }
        }

        Err(QnmError::MidpointNonConvergence {
            max_iter: self.config.max_iter + self.config.max_newton_iter,
            initial_residual: initial_res,
            residual: last_res,
            tol: self.config.tol,
        })
    }
}

/// Applies one Newton-orthogonal leaf projection step (`QNM-BRIDGE-SPEC.md` §3.3.4):
/// $$x \leftarrow x - \frac{\psi(x) - \psi_0}{\|\nabla \psi(x)\|_2^2} \nabla \psi(x)$$
pub fn project_manifold_leaf(
    manifold: &dyn LiePoissonManifold,
    x: &DVector<f64>,
    psi_0: f64,
) -> DVector<f64> {
    let grad = manifold.casimir_grad(x);
    let grad_norm_sq = grad.norm_squared();
    if grad_norm_sq <= 1e-30 {
        return x.clone();
    }
    let residual = manifold.casimir(x) - psi_0;
    x - (residual / grad_norm_sq) * grad
}

/// Exact orthogonal projection onto the multi-Casimir affine vertex leaf
/// $\{p \in \mathbb{R}^n : N_{\ker}^\top p = \psi_{\ker,0}\}$ of a [`GraphPoissonAlgebra`].
pub fn project_coalgebra_vertex_leaf(
    alg: &GraphPoissonAlgebra,
    p: &DVector<f64>,
    psi_ker_0: &DVector<f64>,
) -> Result<DVector<f64>, QnmError> {
    if p.len() != alg.vertex_dim() {
        return Err(QnmError::DimensionMismatch {
            expected: alg.vertex_dim(),
            actual: p.len(),
            context: "project_coalgebra_vertex_leaf p",
        });
    }
    if psi_ker_0.len() != alg.vertex_casimir_dim() {
        return Err(QnmError::DimensionMismatch {
            expected: alg.vertex_casimir_dim(),
            actual: psi_ker_0.len(),
            context: "project_coalgebra_vertex_leaf psi_ker_0",
        });
    }
    if alg.vertex_casimir_dim() == 0 {
        return Ok(p.clone());
    }
    let basis = alg.vertex_casimir_basis();
    let drift = basis.transpose() * p - psi_ker_0;
    Ok(p - basis * drift)
}

/// Evaluates the pre-projection normal stress scalar (`QNM-BRIDGE-SPEC.md` §3.3.5) on a
/// [`LiePoissonManifold`] without mutating `x_t`:
/// $$\sigma_{\text{stress}}(x_t, \tilde{f}) = \frac{|(\nabla_x \psi(x_t))^\top \tilde{f}|}{\|\nabla_x \psi(x_t)\|_2 + 10^{-12}}$$
pub fn boundary_stress_manifold(
    manifold: &dyn LiePoissonManifold,
    x_t: &DVector<f64>,
    unconstrained_force: &DVector<f64>,
) -> Result<f64, QnmError> {
    if x_t.len() != manifold.dim() || unconstrained_force.len() != manifold.dim() {
        return Err(QnmError::DimensionMismatch {
            expected: manifold.dim(),
            actual: unconstrained_force.len(),
            context: "boundary_stress_manifold",
        });
    }
    let grad = manifold.casimir_grad(x_t);
    Ok(grad.dot(unconstrained_force).abs() / (grad.norm() + STRESS_GRAD_EPS))
}

/// Unconstrained counterfactual force probe $\tilde{f}_\phi(Z_t, a_t) = (\tilde{f}_p, \tilde{f}_w) \in \mathbb{R}^n \times \mathbb{R}^m$
/// over the Dani–Mainkar coalgebra $\mathfrak{g}(G_{\text{core}})^* \cong \mathbb{R}^n_p \oplus \mathbb{R}^m_w$.
#[derive(Debug, Clone)]
pub struct CoalgebraForceProbe {
    /// Unconstrained force probe in the $n$-dimensional vertex arena $\mathbb{R}^n_p$.
    pub vertex_force: DVector<f64>,
    /// Unconstrained `†`-surgery / edge-strain force probe in the $m$-dimensional central charge space $\mathbb{R}^m_w$.
    pub edge_charge_force: DVector<f64>,
}

/// Pre-projection boundary stress diagnostics across $\ker J(w_{\text{seal}}) \oplus \mathbb{R}^m_w$.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BoundaryStressReport {
    /// Directional normal stress (`QNM-BRIDGE-SPEC.md` §3.3.5 formula) against
    /// $\nabla_{(p,w)} \psi(p_t, w_{\text{seal}}) = (P_{\ker} p_t,\; w_{\text{seal}})$.
    pub directional_stress: f64,
    /// Full Euclidean leaf-normal norm $\sqrt{\|P_{\ker} \tilde{f}_p\|_2^2 + \|\tilde{f}_w\|_2^2}$
    /// (immune to orthogonal multi-edge cancellations).
    pub normal_l2_stress: f64,
    /// Vertex-nullspace component $\|P_{\ker} \tilde{f}_p\|_2$ ($0.0$ when $\text{rank } J = n$).
    pub vertex_normal_norm: f64,
    /// Central edge-charge (`†`-surgery) component $\|\tilde{f}_w\|_2$.
    pub edge_charge_norm: f64,
    /// Index and absolute strain $|\tilde{f}_{w,e}|$ of the most heavily pressured sealed relation.
    pub top_stressed_edge: Option<(usize, f64)>,
}

/// Evaluates leaf-normal counterfactual boundary stress on [`GraphPoissonAlgebra`] across
/// $\ker J(w_{\text{seal}}) \oplus \mathbb{R}^m_w$ without mutating `p_t` or `w_seal`.
pub fn boundary_stress_coalgebra(
    alg: &GraphPoissonAlgebra,
    p_t: &DVector<f64>,
    probe: &CoalgebraForceProbe,
) -> Result<BoundaryStressReport, QnmError> {
    if p_t.len() != alg.vertex_dim() || probe.vertex_force.len() != alg.vertex_dim() {
        return Err(QnmError::DimensionMismatch {
            expected: alg.vertex_dim(),
            actual: probe.vertex_force.len(),
            context: "boundary_stress_coalgebra vertex_force",
        });
    }
    if probe.edge_charge_force.len() != alg.edge_dim() {
        return Err(QnmError::DimensionMismatch {
            expected: alg.edge_dim(),
            actual: probe.edge_charge_force.len(),
            context: "boundary_stress_coalgebra edge_charge_force",
        });
    }

    // Basis-invariant vertex-nullspace projections via P_ker = N_ker * N_ker^T.
    let grad_p = alg.project_onto_vertex_nullspace(p_t);
    let normal_fp = alg.project_onto_vertex_nullspace(&probe.vertex_force);

    let w_seal = alg.w_seal();
    let dot_pw = grad_p.dot(&probe.vertex_force)
        + w_seal
            .iter()
            .zip(probe.edge_charge_force.iter())
            .map(|(&wi, &fi)| wi * fi)
            .sum::<f64>();
    let grad_norm = (grad_p.norm_squared()
        + w_seal.iter().map(|&wi| wi * wi).sum::<f64>())
    .sqrt();
    let directional_stress = dot_pw.abs() / (grad_norm + STRESS_GRAD_EPS);

    let vertex_normal_norm = normal_fp.norm();
    let edge_charge_norm = probe.edge_charge_force.norm();
    let normal_l2_stress =
        (vertex_normal_norm * vertex_normal_norm + edge_charge_norm * edge_charge_norm).sqrt();

    let top_stressed_edge = probe
        .edge_charge_force
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
        .map(|(idx, &val)| (idx, val.abs()));

    Ok(BoundaryStressReport {
        directional_stress,
        normal_l2_stress,
        vertex_normal_norm,
        edge_charge_norm,
        top_stressed_edge,
    })
}
