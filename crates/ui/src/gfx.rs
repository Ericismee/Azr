use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use windows::Foundation::{Size, TypedEventHandler};
use windows::Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat};
use windows::Win32::Foundation::{E_INVALIDARG, HMODULE, POINT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};
use windows::Win32::System::WinRT::Composition::{
    ICompositionDrawingSurfaceInterop, ICompositionGraphicsDeviceInterop, ICompositorInterop,
};
use windows::UI::Composition::{
    CompositionDrawingSurface, CompositionGraphicsDevice, Compositor,
    RenderingDeviceReplacedEventArgs,
};
use windows_core::{Error, Interface, Result, HRESULT};

struct Inner {
    comp: Compositor,
    prefer_hw: bool,
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    graphics: CompositionGraphicsDevice,
    token: Option<i64>,
    dirty: Arc<AtomicBool>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(tok) = self.token.take() {
            let _ = self.graphics.RemoveRenderingDeviceReplaced(tok);
        }
    }
}

#[derive(Clone)]
pub struct Gfx {
    inner: Rc<RefCell<Inner>>,
}

thread_local! {
    static SHARED: RefCell<Option<Gfx>> = const { RefCell::new(None) };
}

fn is_device_lost_hr(code: HRESULT) -> bool {
    matches!(
        code.0,
        x if x == (0x887A_0005u32 as i32) // DXGI_ERROR_DEVICE_REMOVED
            || x == (0x887A_0006u32 as i32) // DXGI_ERROR_DEVICE_HUNG
            || x == (0x887A_0007u32 as i32) // DXGI_ERROR_DEVICE_RESET
            || x == (0x887A_0020u32 as i32) // DXGI_ERROR_DRIVER_INTERNAL_ERROR
            || x == (0x8899_000Cu32 as i32) // D2DERR_RECREATE_TARGET
    )
}

fn subscribe_replaced(
    graphics: &CompositionGraphicsDevice,
    dirty: &Arc<AtomicBool>,
) -> Option<i64> {
    let flag = dirty.clone();
    graphics
        .RenderingDeviceReplaced(&TypedEventHandler::<
            CompositionGraphicsDevice,
            RenderingDeviceReplacedEventArgs,
        >::new(move |_, _| {
            flag.store(true, Ordering::Release);
            Ok(())
        }))
        .ok()
}

fn create_pair(prefer_hw: bool) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    if prefer_hw {
        create_device(D3D_DRIVER_TYPE_HARDWARE).or_else(|_| create_device(D3D_DRIVER_TYPE_WARP))
    } else {
        create_device(D3D_DRIVER_TYPE_WARP).or_else(|_| create_device(D3D_DRIVER_TYPE_HARDWARE))
    }
}

impl Gfx {
    pub fn shared(comp: &Compositor) -> Result<Gfx> {
        if let Some(g) = SHARED.with(|c| c.borrow().clone()) {
            if g.ensure_healthy().is_ok() {
                return Ok(g);
            }
            SHARED.with(|c| *c.borrow_mut() = None);
        }
        let g = Self::new(comp)?;
        SHARED.with(|c| *c.borrow_mut() = Some(g.clone()));
        Ok(g)
    }

    pub fn new(comp: &Compositor) -> Result<Gfx> {
        Self::with_hardware(comp, std::env::var_os("AZR_GFX").is_some_and(|v| v == "hw"))
    }

    pub fn new_hardware(comp: &Compositor) -> Result<Gfx> {
        Self::with_hardware(comp, true)
    }

    fn with_hardware(comp: &Compositor, prefer_hw: bool) -> Result<Gfx> {
        let (device, ctx) = create_pair(prefer_hw)?;
        let interop: ICompositorInterop = comp.cast()?;
        let graphics = unsafe { interop.CreateGraphicsDevice(&device)? };
        let dirty = Arc::new(AtomicBool::new(false));
        let token = subscribe_replaced(&graphics, &dirty);
        Ok(Gfx {
            inner: Rc::new(RefCell::new(Inner {
                comp: comp.clone(),
                prefer_hw,
                device,
                ctx,
                graphics,
                token,
                dirty,
            })),
        })
    }

    fn ensure_healthy(&self) -> Result<()> {
        let needs_recover = {
            let inner = self.inner.borrow();
            inner.dirty.load(Ordering::Acquire)
                || unsafe { inner.device.GetDeviceRemovedReason().is_err() }
        };
        if needs_recover {
            self.recover()?;
        }
        Ok(())
    }

    fn recover(&self) -> Result<()> {
        let (comp, prefer_hw, old_graphics, old_tok, dirty) = {
            let mut inner = self.inner.borrow_mut();
            (
                inner.comp.clone(),
                inner.prefer_hw,
                inner.graphics.clone(),
                inner.token.take(),
                inner.dirty.clone(),
            )
        };
        let (device, ctx) = create_pair(prefer_hw)?;
        let set_res = old_graphics
            .cast::<ICompositionGraphicsDeviceInterop>()
            .and_then(|interop| unsafe { interop.SetRenderingDevice(&device) });
        let (graphics, token) = if set_res.is_ok() {
            let tok = old_tok.or_else(|| subscribe_replaced(&old_graphics, &dirty));
            (old_graphics, tok)
        } else {
            if let Some(tok) = old_tok {
                let _ = old_graphics.RemoveRenderingDeviceReplaced(tok);
            }
            let interop: ICompositorInterop = comp.cast()?;
            let g = unsafe { interop.CreateGraphicsDevice(&device)? };
            let tok = subscribe_replaced(&g, &dirty);
            (g, tok)
        };
        dirty.store(false, Ordering::Release);
        let mut inner = self.inner.borrow_mut();
        inner.device = device;
        inner.ctx = ctx;
        inner.graphics = graphics;
        inner.token = token;
        Ok(())
    }

    fn should_retry(&self, err: &Error) -> bool {
        is_device_lost_hr(err.code()) || {
            let inner = self.inner.borrow();
            inner.dirty.load(Ordering::Acquire)
                || unsafe { inner.device.GetDeviceRemovedReason().is_err() }
        }
    }

    pub fn d3d_device(&self) -> Result<windows::Graphics::DirectX::Direct3D11::IDirect3DDevice> {
        self.ensure_healthy()?;
        let device = self.inner.borrow().device.clone();
        let dxgi: IDXGIDevice = device.cast()?;
        let insp = unsafe {
            windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?
        };
        insp.cast()
    }

    pub fn new_surface(&self, w: u32, h: u32) -> Result<CompositionDrawingSurface> {
        self.ensure_healthy()?;
        let create = || {
            self.inner.borrow().graphics.CreateDrawingSurface(
                Size {
                    Width: w as f32,
                    Height: h as f32,
                },
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                DirectXAlphaMode::Premultiplied,
            )
        };
        match create() {
            Ok(s) => Ok(s),
            Err(e) if self.should_retry(&e) => {
                self.recover()?;
                create()
            }
            Err(e) => Err(e),
        }
    }

    pub fn copy_into(
        &self,
        surface: &CompositionDrawingSurface,
        tex: &ID3D11Texture2D,
        w: u32,
        h: u32,
    ) -> Result<()> {
        self.ensure_healthy()?;
        let do_copy = || -> Result<()> {
            let cur = surface.SizeInt32()?;
            if cur.Width != w as i32 || cur.Height != h as i32 {
                surface.Resize(windows::Graphics::SizeInt32 {
                    Width: w as i32,
                    Height: h as i32,
                })?;
            }
            let interop: ICompositionDrawingSurfaceInterop = surface.cast()?;
            let ctx = self.inner.borrow().ctx.clone();
            unsafe {
                let mut offset = POINT::default();
                let dest: ID3D11Texture2D = interop.BeginDraw(None, &mut offset)?;
                let src = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: w,
                    bottom: h,
                    back: 1,
                };
                ctx.CopySubresourceRegion(
                    &dest,
                    0,
                    offset.x as u32,
                    offset.y as u32,
                    0,
                    tex,
                    0,
                    Some(&src),
                );
                interop.EndDraw()?;
            }
            Ok(())
        };
        match do_copy() {
            Ok(()) => Ok(()),
            Err(e) if self.should_retry(&e) => {
                self.recover()?;
                do_copy()
            }
            Err(e) => Err(e),
        }
    }

    pub fn surface_from_bgra(
        &self,
        w: u32,
        h: u32,
        bgra: &[u8],
    ) -> Result<CompositionDrawingSurface> {
        let expected = (w as usize)
            .checked_mul(h as usize)
            .and_then(|n| n.checked_mul(4));
        if w == 0 || h == 0 || expected != Some(bgra.len()) {
            return Err(Error::from(E_INVALIDARG));
        }
        self.ensure_healthy()?;
        let create = || -> Result<CompositionDrawingSurface> {
            let (graphics, ctx) = {
                let inner = self.inner.borrow();
                (inner.graphics.clone(), inner.ctx.clone())
            };
            let surface = graphics.CreateDrawingSurface(
                Size {
                    Width: w as f32,
                    Height: h as f32,
                },
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                DirectXAlphaMode::Premultiplied,
            )?;
            let interop: ICompositionDrawingSurfaceInterop = surface.cast()?;
            unsafe {
                let mut offset = POINT::default();
                let tex: ID3D11Texture2D = interop.BeginDraw(None, &mut offset)?;
                let region = D3D11_BOX {
                    left: offset.x as u32,
                    top: offset.y as u32,
                    front: 0,
                    right: offset.x as u32 + w,
                    bottom: offset.y as u32 + h,
                    back: 1,
                };
                ctx.UpdateSubresource(&tex, 0, Some(&region), bgra.as_ptr() as *const _, w * 4, 0);
                interop.EndDraw()?;
            }
            Ok(surface)
        };
        match create() {
            Ok(s) => Ok(s),
            Err(e) if self.should_retry(&e) => {
                self.recover()?;
                create()
            }
            Err(e) => Err(e),
        }
    }
}

fn create_device(
    kind: windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE,
) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut ctx = None;
    unsafe {
        D3D11CreateDevice(
            None::<&IDXGIAdapter>,
            kind,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut ctx),
        )?;
    }
    Ok((
        device.ok_or_else(Error::from_thread)?,
        ctx.ok_or_else(Error::from_thread)?,
    ))
}
