const { app, BrowserWindow, Menu, ipcMain, safeStorage } = require('electron');
const path = require('path');
const fs = require('fs/promises');
const fsSync = require('fs');
const os = require('os');
const { spawnSync } = require('child_process');
const crypto = require('crypto');
const { Client, Authenticator } = require('minecraft-launcher-core');
const { Auth } = require('msmc');
const AdmZip = require('adm-zip');

const NICK_VALIDO = /^[A-Za-z0-9_]{3,16}$/;
const RUTA_INICIAL = path.join(__dirname, 'src', 'index.html');
const RUTA_DATOS = path.join(app.getPath('appData'), 'bardoclient');
const ARCHIVO_CONFIG = path.join(RUTA_DATOS, 'config.json');
const URL_MANIFIESTO_REMOTO = 'https://raw.githubusercontent.com/NISUAY/bardoapi/main/manifiesto.json';
const URL_META_FABRIC = 'https://meta.fabricmc.net/v2/versions/loader';
const URL_META_QUILT = 'https://meta.quiltmc.org/v3/versions/loader';
const URL_ADOPTIUM_BINARIO = 'https://api.adoptium.net/v3/binary/latest';
const RAM_MINIMA_GB = 0.5;
const RAM_MAXIMA_GB = 32;
const RAICES_OVERRIDES_PERMITIDAS = new Set(['config', 'defaultconfigs', 'resourcepacks', 'shaderpacks', 'kubejs', 'scripts', 'datapacks']);
const MAX_ENTRADAS_OVERRIDES = 5000;
const MAX_BYTES_OVERRIDES = 512 * 1024 * 1024;
let colaDeConfig = Promise.resolve();
let loginMicrosoftEnCurso = false;
let juegoEnCurso = false;
let instalacionEnCurso = false;
let ventanaPrincipal = null;
const descargasJavaEnCurso = new Map();

function normalizarNombreLoader(valor) {
  const loader = String(valor || 'vanilla').trim().toLowerCase();
  if (loader === 'fabric-loader' || loader === 'fabric') return 'fabric';
  if (loader === 'quilt-loader' || loader === 'quilt') return 'quilt';
  if (loader === 'forge' || loader === 'neoforge' || loader === 'vanilla') return loader;
  return loader;
}

app.setPath('userData', RUTA_DATOS);

function obtenerLimiteRamRecomendado() {
  const totalGb = os.totalmem() / (1024 ** 3);
  const recomendado = Math.floor((totalGb - 1) * 10) / 10;
  return Math.max(1.5, Math.min(RAM_MAXIMA_GB, recomendado));
}

function normalizarRam(ram) {
  const valor = Number(ram);
  if (!Number.isFinite(valor)) return Math.min(4, obtenerLimiteRamRecomendado());
  return Math.round(Math.max(RAM_MINIMA_GB, Math.min(obtenerLimiteRamRecomendado(), valor)) * 10) / 10;
}

function opcionesMemoriaMclc(ramGb) {
  const maximoMb = Math.round(Number(ramGb) * 1024);
  return { max: maximoMb, min: Math.min(512, maximoMb) };
}

function normalizarConfig(config = {}) {
  const cuentaMicrosoft = config.tipoCuenta === 'microsoft';
  const cuentaOffline = config.tipoCuenta === 'offline';
  return {
    version: 1,
    ...(NICK_VALIDO.test(config.nick || '') && { nick: config.nick }),
    ...(cuentaMicrosoft || cuentaOffline ? { tipoCuenta: config.tipoCuenta } : {}),
    ...(cuentaMicrosoft && typeof config.token === 'string' ? { token: config.token } : { token: null }),
    ...(cuentaMicrosoft && typeof config.uuid === 'string' ? { uuid: config.uuid } : {}),
    ram: normalizarRam(config.ram),
    fullscreen: Boolean(config.fullscreen)
  };
}

async function leerConfig() {
  try {
    return normalizarConfig(JSON.parse(await fs.readFile(ARCHIVO_CONFIG, 'utf8')));
  } catch (error) {
    if (error.code && error.code !== 'ENOENT') console.warn('[Bardo] config.json inválido:', error.message);
    return normalizarConfig();
  }
}

async function escribirConfig(cambios) {
  await fs.mkdir(app.getPath('userData'), { recursive: true });
  const config = normalizarConfig({ ...await leerConfig(), ...cambios });
  const temporal = `${ARCHIVO_CONFIG}.${process.pid}.${Date.now()}.tmp`;
  await fs.writeFile(temporal, JSON.stringify(config, null, 2), { encoding: 'utf8', mode: 0o600 });
  await fs.rename(temporal, ARCHIVO_CONFIG);
}

function actualizarConfig(cambios) {
  const tarea = colaDeConfig.then(() => escribirConfig(cambios));
  colaDeConfig = tarea.catch(() => undefined);
  return tarea;
}

function cifrarToken(token) {
  if (!safeStorage.isEncryptionAvailable()) {
    throw new Error('El cifrado seguro del sistema no está disponible.');
  }
  return `dpapi:${safeStorage.encryptString(token).toString('base64')}`;
}

function descifrarToken(token) {
  if (typeof token !== 'string' || !token.startsWith('dpapi:')) {
    throw new Error('La sesión de Microsoft guardada no es válida. Inicia sesión nuevamente.');
  }
  if (!safeStorage.isEncryptionAvailable()) {
    throw new Error('El cifrado seguro del sistema no está disponible. Inicia sesión nuevamente.');
  }
  try {
    return JSON.parse(safeStorage.decryptString(Buffer.from(token.slice(6), 'base64')));
  } catch {
    throw new Error('No se pudo leer la sesión de Microsoft. Inicia sesión nuevamente.');
  }
}

function crearClienteMicrosoft() {
  return new Auth({
    client_id: '00000000402b5328',
    redirect: 'https://login.live.com/oauth20_desktop.srf',
    prompt: 'select_account'
  });
}

async function guardarSesionMicrosoft(minecraft) {
  if (!minecraft.profile?.name || !minecraft.profile.id || !minecraft.mcToken) {
    throw new Error('Microsoft no devolvió un perfil válido de Minecraft Java.');
  }
  const credenciales = minecraft.getToken(true);
  const secretoCifrado = cifrarToken(JSON.stringify({
    accessToken: minecraft.mcToken,
    refreshToken: credenciales.refresh,
    expiraEn: credenciales.exp,
    xuid: credenciales.xuid
  }));
  await actualizarConfig({
    nick: minecraft.profile.name,
    tipoCuenta: 'microsoft',
    token: secretoCifrado,
    uuid: minecraft.profile.id
  });
}

async function obtenerAutorizacionDeJuego(config) {
  if (config.tipoCuenta !== 'microsoft') return Authenticator.getAuth(config.nick);

  const sesion = descifrarToken(config.token);
  if (typeof sesion.refreshToken !== 'string' || !sesion.refreshToken) {
    throw new Error('La sesión de Microsoft expiró. Inicia sesión nuevamente.');
  }

  try {
    // Se renueva antes de lanzar: cubre tokens vencidos y mantiene la sesión oficial.
    const xbox = await crearClienteMicrosoft().refresh(sesion.refreshToken);
    const minecraft = await xbox.getMinecraft();
    await guardarSesionMicrosoft(minecraft);
    return minecraft.mclc();
  } catch (error) {
    console.warn('[Bardo] No se pudo renovar la sesión Microsoft:', error.message);
    throw new Error('La sesión de Microsoft ya no es válida. Inicia sesión nuevamente.');
  }
}

async function prepararAlmacenamiento() {
  await fs.mkdir(app.getPath('userData'), { recursive: true });
  await colaDeConfig;
  try { await fs.access(ARCHIVO_CONFIG); }
  catch (error) {
    if (error.code !== 'ENOENT') throw error;
    await escribirConfig({});
  }
}

function normalizarCatalogoRemoto(manifiesto) {
  const fuente = Array.isArray(manifiesto?.instancias)
    ? manifiesto.instancias
    : (Array.isArray(manifiesto?.servidores) ? manifiesto.servidores : null);
  if (!fuente) {
    throw new Error('El manifiesto remoto no contiene una lista de servidores válida.');
  }

  const servidores = fuente
    .filter(servidor => servidor && typeof servidor === 'object')
    .map(servidor => {
      const versionPublicada = servidor.mcVersion ?? servidor.minecraftVersion ?? servidor.versionMinecraft ?? servidor.version;
      const loaderPublicado = servidor.loader ?? servidor.modLoader ?? servidor.cargadorMods;
      const cargadorMods = normalizarNombreLoader(loaderPublicado);
      return {
      id: typeof servidor.id === 'string' ? servidor.id.trim() : '',
      nombre: typeof servidor.nombre === 'string' ? servidor.nombre.trim() : '',
      activo: servidor.visible !== false && servidor.activo !== false,
      versionMinecraft: typeof versionPublicada === 'string' ? versionPublicada.trim() : '',
      requiereMods: cargadorMods !== 'vanilla',
      cargadorMods,
      loaderEtiqueta: typeof loaderPublicado === 'string' ? loaderPublicado.trim() : cargadorMods,
      versionLoader: typeof servidor.loaderVersion === 'string' ? servidor.loaderVersion.trim() : '',
      iconUrl: typeof servidor.iconUrl === 'string' ? servidor.iconUrl.trim() : '',
      overridesUrl: typeof servidor.overridesUrl === 'string' ? servidor.overridesUrl.trim() : '',
      overridesHash: typeof servidor.overridesHash === 'string' ? servidor.overridesHash.trim().toLowerCase() : '',
      tieneListaMods: Array.isArray(servidor.files),
      files: Array.isArray(servidor.files) ? servidor.files
        .filter(archivo => archivo && typeof archivo === 'object')
        .map(archivo => ({
          path: typeof archivo.path === 'string' ? archivo.path.replace(/\\/g, '/').replace(/^\/+/, '') : '',
          download: typeof (archivo.download || archivo.downloads?.[0]) === 'string'
            ? String(archivo.download || archivo.downloads?.[0]).trim() : '',
          sha1: typeof archivo.sha1 === 'string' ? archivo.sha1.trim().toLowerCase() : (typeof archivo.hashes?.sha1 === 'string' ? archivo.hashes.sha1.trim().toLowerCase() : ''),
          sha512: typeof archivo.sha512 === 'string' ? archivo.sha512.trim().toLowerCase() : (typeof archivo.hashes?.sha512 === 'string' ? archivo.hashes.sha512.trim().toLowerCase() : '')
        }))
        .filter(archivo => /^mods\/.+\.jar$/i.test(archivo.path) && /^https:\/\//i.test(archivo.download) && !archivo.path.includes('..'))
        : []
      };
    })
    .filter(servidor => servidor.id && servidor.nombre && servidor.versionMinecraft);

  if (!servidores.length) throw new Error('El manifiesto remoto no contiene servidores utilizables.');
  return servidores;
}

async function descargarCatalogoRemoto() {
  const controlador = new AbortController();
  const temporizador = setTimeout(() => controlador.abort(), 20000);

  try {
    const url = new URL(URL_MANIFIESTO_REMOTO);
    // GitHub puede servir el raw desde CDN; este parámetro evita reutilizar una
    // respuesta de una navegación anterior sin introducir estado local.
    url.searchParams.set('_', String(Date.now()));
    const respuesta = await fetch(url, {
      cache: 'no-store',
      headers: { Accept: 'application/json', 'Cache-Control': 'no-cache', Pragma: 'no-cache' },
      signal: controlador.signal
    });
    if (!respuesta.ok) throw new Error(`Respuesta HTTP ${respuesta.status}.`);
    const instancias = normalizarCatalogoRemoto(await respuesta.json());
    console.info('[Bardo] Manifiesto remoto cargado:', instancias.map(instancia => `${instancia.id} (${instancia.versionMinecraft} · ${instancia.loaderEtiqueta})`).join(', '));
    return instancias;
  } finally {
    clearTimeout(temporizador);
  }
}

ipcMain.handle('pizarra:leer-remota', async () => {
  try {
    const servidores = await descargarCatalogoRemoto();
    return { servidores, origen: 'remoto' };
  } catch (error) {
    console.warn('[Bardo] No se pudo leer el manifiesto remoto:', error.message);
    throw new Error('No se pudo obtener el manifiesto remoto. Verifica que el repositorio y manifiesto.json sean públicos.');
  }
});

ipcMain.handle('config:guardar-nick', async (_evento, nick) => {
  if (typeof nick !== 'string' || !NICK_VALIDO.test(nick)) throw new Error('Nick inválido.');
  await actualizarConfig({ nick, tipoCuenta: 'offline', token: null, uuid: undefined });
  return { ok: true, username: nick };
});

// Perfil de sólo lectura: el renderer nunca recibe token ni credenciales.
ipcMain.handle('config:obtener-perfil', async () => {
  await colaDeConfig;
  const { nick, tipoCuenta, uuid, ram, fullscreen } = await leerConfig();
  return { nick: nick || null, tipoCuenta: tipoCuenta || null, uuid: uuid || null, ram, fullscreen };
});

ipcMain.handle('config:guardar-ram', async (_evento, ram) => {
  const valor = Number(ram);
  const limite = obtenerLimiteRamRecomendado();
  if (!Number.isFinite(valor) || valor < RAM_MINIMA_GB || valor > limite) {
    throw new Error(`La RAM debe estar entre ${RAM_MINIMA_GB} y ${limite} GB.`);
  }
  const redondeado = Math.round(valor * 10) / 10;
  await actualizarConfig({ ram: redondeado });
  return { ok: true, ram: redondeado };
});

ipcMain.handle('config:obtener-ajustes', async () => {
  await colaDeConfig;
  const { ram, fullscreen } = await leerConfig();
  return {
    ram,
    fullscreen,
    ramMinima: RAM_MINIMA_GB,
    ramMaxima: obtenerLimiteRamRecomendado(),
    ramTotal: Math.floor((os.totalmem() / (1024 ** 3)) * 10) / 10
  };
});

ipcMain.handle('config:guardar-fullscreen', async (_evento, fullscreen) => {
  if (typeof fullscreen !== 'boolean') throw new Error('El valor de pantalla completa no es válido.');
  await actualizarConfig({ fullscreen });
  return { ok: true, fullscreen };
});

ipcMain.handle('auth:cerrar-sesion', async () => {
  await actualizarConfig({ nick: undefined, tipoCuenta: undefined, token: null, uuid: undefined });
  return { ok: true };
});

ipcMain.handle('auth:microsoft', async () => {
  if (loginMicrosoftEnCurso) throw new Error('Ya hay un inicio de sesión en curso.');
  loginMicrosoftEnCurso = true;
  try {
    const auth = crearClienteMicrosoft();
    const xbox = await auth.launch('electron', {
      parent: BrowserWindow.getFocusedWindow(),
      modal: true,
      width: 500,
      height: 650,
      resizable: false,
      title: 'Iniciar sesión con Microsoft',
      webPreferences: { nodeIntegration: false, contextIsolation: true, sandbox: true }
    });
    const minecraft = await xbox.getMinecraft();
    await guardarSesionMicrosoft(minecraft);
    return { ok: true, username: minecraft.profile.name };
  } finally {
    loginMicrosoftEnCurso = false;
  }
});

function enviarProgresoJuego(datos) {
  if (!ventanaPrincipal || ventanaPrincipal.isDestroyed()) return;
  ventanaPrincipal.webContents.send('juego:progreso', datos);
}

function normalizarInstanciaParaLanzamiento(instancia) {
  if (!instancia || typeof instancia !== 'object') throw new Error('No hay una instancia válida seleccionada.');

  const id = typeof instancia.id === 'string' ? instancia.id.trim() : '';
  const nombre = typeof instancia.nombre === 'string' ? instancia.nombre.trim() : '';
  const versionMinecraft = typeof instancia.versionMinecraft === 'string' ? instancia.versionMinecraft.trim() : '';
  const cargadorMods = normalizarNombreLoader(instancia.cargadorMods);
  const requiereMods = Boolean(instancia.requiereMods);

  if (!/^[a-zA-Z0-9_-]{1,64}$/.test(id)) throw new Error('El ID de la instancia no es seguro.');
  if (!/^\d+\.\d+(?:\.\d+)?(?:-[A-Za-z0-9._-]+)?$/.test(versionMinecraft)) {
    throw new Error('La versión de Minecraft no es válida.');
  }

  if (!['vanilla', 'fabric', 'forge', 'neoforge', 'quilt'].includes(cargadorMods)) throw new Error('El cargador de mods indicado no es compatible.');
  const versionLoader = typeof instancia.versionLoader === 'string' ? instancia.versionLoader.trim() : '';
  const overridesUrl = typeof instancia.overridesUrl === 'string' ? instancia.overridesUrl.trim() : '';
  const overridesHash = typeof instancia.overridesHash === 'string' ? instancia.overridesHash.trim().toLowerCase() : '';
  if (overridesUrl && !/^https:\/\//i.test(overridesUrl)) throw new Error('La URL de overrides debe usar HTTPS.');
  const tieneListaMods = Boolean(instancia.tieneListaMods || Array.isArray(instancia.files));
  const files = Array.isArray(instancia.files) ? instancia.files
    .filter(archivo => archivo && typeof archivo === 'object')
    .map(archivo => ({
      path: typeof archivo.path === 'string' ? archivo.path.replace(/\\/g, '/').replace(/^\/+/, '') : '',
      download: typeof archivo.download === 'string' ? archivo.download.trim() : '',
      sha1: typeof archivo.sha1 === 'string' ? archivo.sha1.trim().toLowerCase() : '',
      sha512: typeof archivo.sha512 === 'string' ? archivo.sha512.trim().toLowerCase() : ''
    }))
    .filter(archivo => /^mods\/.+\.jar$/i.test(archivo.path) && /^https:\/\//i.test(archivo.download) && !archivo.path.includes('..'))
    : [];
  return { id, nombre, versionMinecraft, cargadorMods, requiereMods, versionLoader, overridesUrl, overridesHash, tieneListaMods, files };
}

function rutaInstancia(id) {
  return path.join(app.getPath('userData'), 'instances', id);
}

function rutaEstadoInstalacion(id) {
  return path.join(rutaInstancia(id), 'estado-instalacion.json');
}

function datosClaveInstancia(instancia) {
  return {
    id: instancia.id,
    versionMinecraft: instancia.versionMinecraft,
    cargadorMods: instancia.cargadorMods,
    requiereMods: instancia.requiereMods,
    versionLoader: instancia.versionLoader || null,
    overridesUrl: instancia.overridesUrl || null,
    overridesHash: instancia.overridesHash || null,
    tieneListaMods: instancia.tieneListaMods,
    files: instancia.files.map(archivo => ({ path: archivo.path, sha1: archivo.sha1 || null, sha512: archivo.sha512 || null }))
  };
}

function huellaInstancia(instancia) {
  return JSON.stringify(datosClaveInstancia(instancia));
}

async function leerEstadoInstalacion(instancia) {
  try {
    const estado = JSON.parse(await fs.readFile(rutaEstadoInstalacion(instancia.id), 'utf8'));
    if (estado?.huella !== huellaInstancia(instancia)) return { estado: 'desactualizado' };
    const gameDirectory = path.join(rutaInstancia(instancia.id), '.minecraft');
    for (const mod of instancia.files) {
      if (!await archivoModEsValido(rutaSeguraEnDirectorio(gameDirectory, mod.path), mod)) return { estado: 'desactualizado' };
    }
    return { estado: 'listo' };
  } catch (error) {
    if (error.code !== 'ENOENT') console.warn('[Bardo] Estado de instalación inválido:', error.message);
    return { estado: 'no-instalado' };
  }
}

async function guardarEstadoInstalacion(instancia) {
  const archivo = rutaEstadoInstalacion(instancia.id);
  const temporal = `${archivo}.${process.pid}.${Date.now()}.tmp`;
  const contenido = {
    esquema: 1,
    huella: huellaInstancia(instancia),
    instancia: datosClaveInstancia(instancia),
    instaladoEn: new Date().toISOString()
  };
  await fs.mkdir(path.dirname(archivo), { recursive: true });
  await fs.writeFile(temporal, JSON.stringify(contenido, null, 2), 'utf8');
  await fs.rename(temporal, archivo);
}

async function escribirInfoInstancia(instancia) {
  const contenido = [
    `Nombre: ${instancia.nombre || instancia.id}`,
    `ID: ${instancia.id}`,
    `Versión: ${instancia.versionMinecraft}`,
    `Cargador: ${instancia.cargadorMods}`,
    ''
  ].join('\r\n');
  await fs.writeFile(path.join(rutaInstancia(instancia.id), 'info.txt'), contenido, 'utf8');
}

function rutaSeguraEnDirectorio(raiz, relativa) {
  const normalizada = String(relativa || '').replace(/\\/g, '/').replace(/^\/+/, '');
  if (!normalizada || normalizada.includes('..')) throw new Error('La ruta del manifiesto no es segura.');
  const destino = path.resolve(raiz, ...normalizada.split('/'));
  const raizResuelta = path.resolve(raiz) + path.sep;
  if (!destino.startsWith(raizResuelta)) throw new Error('La ruta del manifiesto sale de la instancia.');
  return destino;
}

async function hashDeArchivo(archivo, algoritmo) {
  return crypto.createHash(algoritmo).update(await fs.readFile(archivo)).digest('hex');
}

async function archivoModEsValido(archivo, mod) {
  try {
    const estadisticas = await fs.stat(archivo);
    if (!estadisticas.isFile()) return false;
    if (mod.sha512) return (await hashDeArchivo(archivo, 'sha512')) === mod.sha512;
    if (mod.sha1) return (await hashDeArchivo(archivo, 'sha1')) === mod.sha1;
    return estadisticas.size > 0;
  } catch { return false; }
}

async function descargarBufferSeguro(url, etiqueta) {
  const controlador = new AbortController();
  const temporizador = setTimeout(() => controlador.abort(), 60000);
  try {
    const respuesta = await fetch(url, { signal: controlador.signal, headers: { Accept: 'application/octet-stream' } });
    if (!respuesta.ok) throw new Error(etiqueta + ': HTTP ' + respuesta.status + '.');
    return Buffer.from(await respuesta.arrayBuffer());
  } finally { clearTimeout(temporizador); }
}

async function listarJarsRecursivos(raiz, relativa = '') {
  let entradas = [];
  try { entradas = await fs.readdir(path.join(raiz, relativa), { withFileTypes: true }); } catch (error) {
    if (error.code === 'ENOENT') return [];
    throw error;
  }
  const archivos = [];
  for (const entrada of entradas) {
    const siguiente = path.join(relativa, entrada.name);
    if (entrada.isDirectory()) archivos.push(...await listarJarsRecursivos(raiz, siguiente));
    else if (entrada.isFile() && entrada.name.toLowerCase().endsWith('.jar')) archivos.push(siguiente);
  }
  return archivos;
}

async function sincronizarModsDeInstancia(instancia, gameDirectory) {
  if (!instancia.tieneListaMods) return;
  const carpetaMods = path.join(gameDirectory, 'mods');
  await fs.mkdir(carpetaMods, { recursive: true });
  const esperados = new Set(instancia.files.map(mod => mod.path.toLowerCase()));
  const existentes = await listarJarsRecursivos(carpetaMods);
  await Promise.all(existentes.map(async relativa => {
    const clave = ('mods/' + relativa.split(path.sep).join('/')).toLowerCase();
    if (!esperados.has(clave)) await fs.rm(path.join(carpetaMods, relativa), { force: true });
  }));
  const total = instancia.files.length || 1;
  let procesados = 0;
  for (const mod of instancia.files) {
    const destino = rutaSeguraEnDirectorio(carpetaMods, mod.path.slice('mods/'.length));
    if (!await archivoModEsValido(destino, mod)) {
      enviarProgresoJuego({ estado: 'descargando', mensaje: 'DESCARGANDO MODS...', porcentaje: Math.round((procesados / total) * 100) });
      const datos = await descargarBufferSeguro(mod.download, 'No se pudo descargar ' + path.basename(mod.path));
      if (mod.sha512 && crypto.createHash('sha512').update(datos).digest('hex') !== mod.sha512) throw new Error('El hash SHA-512 no coincide para ' + path.basename(mod.path) + '.');
      if (mod.sha1 && crypto.createHash('sha1').update(datos).digest('hex') !== mod.sha1) throw new Error('El hash SHA-1 no coincide para ' + path.basename(mod.path) + '.');
      await fs.mkdir(path.dirname(destino), { recursive: true });
      const temporal = destino + '.' + process.pid + '.' + Date.now() + '.tmp';
      await fs.writeFile(temporal, datos);
      await fs.rename(temporal, destino);
    }
    procesados += 1;
    enviarProgresoJuego({ estado: 'descargando', mensaje: 'DESCARGANDO MODS...', porcentaje: Math.round((procesados / total) * 100) });
  }
}

async function aplicarOverridesDeInstancia(instancia, gameDirectory) {
  if (!instancia.overridesUrl) return;
  enviarProgresoJuego({ estado: 'descargando', mensaje: 'APLICANDO CONFIGURACIÓN...', porcentaje: 0 });
  const datos = await descargarBufferSeguro(instancia.overridesUrl, 'No se pudieron descargar los overrides');
  if (instancia.overridesHash && crypto.createHash('sha256').update(datos).digest('hex') !== instancia.overridesHash) throw new Error('El hash de overrides no coincide.');
  const zip = new AdmZip(datos);
  const entradas = zip.getEntries();
  if (entradas.length > MAX_ENTRADAS_OVERRIDES) throw new Error('El paquete de overrides contiene demasiados archivos.');
  let bytesExtraidos = 0;
  for (const entrada of entradas) {
    if (entrada.isDirectory) continue;
    const relativa = String(entrada.entryName || '').replace(/\\/g, '/').replace(/^\/+/, '');
    const raiz = relativa.split('/')[0].toLowerCase();
    if (!relativa || relativa.includes('..') || !RAICES_OVERRIDES_PERMITIDAS.has(raiz)) continue;
    const contenido = entrada.getData();
    bytesExtraidos += contenido.length;
    if (bytesExtraidos > MAX_BYTES_OVERRIDES) throw new Error('El paquete de overrides supera el límite de seguridad.');
    const destino = rutaSeguraEnDirectorio(gameDirectory, relativa);
    await fs.mkdir(path.dirname(destino), { recursive: true });
    await fs.writeFile(destino, contenido);
  }
  enviarProgresoJuego({ estado: 'descargando', mensaje: 'APLICANDO CONFIGURACIÓN...', porcentaje: 100 });
}

function porcentajeDeProgreso(progreso) {
  const total = Number(progreso?.total);
  const tarea = Number(progreso?.task);
  if (!Number.isFinite(total) || total <= 0 || !Number.isFinite(tarea)) return null;
  return Math.max(0, Math.min(100, Math.round((tarea / total) * 100)));
}

function obtenerVersionJava(ejecutable) {
  const resultado = spawnSync(ejecutable, ['-version'], {
    encoding: 'utf8',
    windowsHide: true,
    timeout: 5000
  });
  const salida = `${resultado.stdout || ''}\n${resultado.stderr || ''}`;
  const coincidencia = salida.match(/version\s+"([^"]+)"/i);
  if (resultado.error || !coincidencia) return null;

  const version = coincidencia[1];
  const mayor = Number(version.startsWith('1.') ? version.split('.')[1] : version.split('.')[0]);
  return Number.isInteger(mayor) ? { ejecutable, version, mayor } : null;
}

function versionJavaMinimaParaMinecraft(versionMinecraft) {
  const partes = String(versionMinecraft || '').match(/^(\d+)(?:\.(\d+))?(?:\.(\d+))?/);
  if (!partes) return 17;
  const mayor = Number(partes[1]);
  const menor = Number(partes[2] || 0);
  const parche = Number(partes[3] || 0);

  // Desde la nomenclatura 26.x, Minecraft Java requiere Java 25.
  if (mayor >= 26) return 25;
  if (mayor === 1 && (menor > 20 || (menor === 20 && parche >= 5))) return 21;
  if (mayor === 1 && menor >= 18) return 17;
  if (mayor === 1 && menor === 17) return 16;
  return 8;
}

function resolverJavaInstalada(versionMinima) {
  const candidatos = [];
  const directorioPortable = path.join(app.getPath('userData'), 'runtime', 'java', `temurin-${versionMinima}`, 'bin');
  // El runtime gestionado por BardoClient tiene prioridad sobre Java global.
  candidatos.push(path.join(directorioPortable, 'javaw.exe'), path.join(directorioPortable, 'java.exe'));
  const javaHome = process.env.JAVA_HOME;
  if (javaHome) {
    candidatos.push(path.join(javaHome, 'bin', 'javaw.exe'), path.join(javaHome, 'bin', 'java.exe'));
  }

  const programFiles = process.env.ProgramFiles || 'C:\\Program Files';
  for (const proveedor of ['Eclipse Adoptium', 'Java']) {
    const raiz = path.join(programFiles, proveedor);
    if (!fsSync.existsSync(raiz)) continue;
    let carpetas;
    try {
      carpetas = fsSync.readdirSync(raiz, { withFileTypes: true });
    } catch {
      continue;
    }
    for (const carpeta of carpetas) {
      if (!carpeta.isDirectory()) continue;
      const bin = path.join(raiz, carpeta.name, 'bin');
      candidatos.push(path.join(bin, 'javaw.exe'), path.join(bin, 'java.exe'));
    }
  }

  // javaw evita abrir una consola negra al iniciar Minecraft en Windows.
  candidatos.push('javaw.exe', 'java.exe');

  const revisados = new Set();
  for (const candidato of candidatos) {
    if (revisados.has(candidato)) continue;
    revisados.add(candidato);
    const java = obtenerVersionJava(candidato);
    if (java?.mayor >= versionMinima) return java;
  }
  return null;
}

async function descargarRuntimeTemurin(versionJava) {
  const arquitectura = process.arch === 'arm64' ? 'aarch64' : 'x64';
  const directorioJava = path.join(app.getPath('userData'), 'runtime', 'java');
  const destino = path.join(directorioJava, `temurin-${versionJava}`);
  const temporal = path.join(directorioJava, `.temurin-${versionJava}-${process.pid}-${Date.now()}.tmp`);
  const construirUrl = tipo => `${URL_ADOPTIUM_BINARIO}/${versionJava}/ga/windows/${arquitectura}/${tipo}/hotspot/normal/eclipse`;

  enviarProgresoJuego({ estado: 'descargando', mensaje: `DESCARGANDO JAVA ${versionJava}...`, porcentaje: 0 });
  const controlador = new AbortController();
  const temporizador = setTimeout(() => controlador.abort(), 10 * 60 * 1000);
  try {
    // El endpoint binario de Adoptium negocia la descarga por redirección y
    // rechaza explícitamente Accept: application/zip con HTTP 406.
    let tipoRuntime = 'jre';
    let respuesta = await fetch(construirUrl(tipoRuntime), { signal: controlador.signal });
    // Algunas combinaciones/arquitecturas sólo se distribuyen como JDK. El JDK
    // incluye el mismo runtime para ejecutar Minecraft y es un fallback seguro.
    if (!respuesta.ok && respuesta.status === 404) {
      tipoRuntime = 'jdk';
      respuesta = await fetch(construirUrl(tipoRuntime), { signal: controlador.signal });
    }
    if (!respuesta.ok) throw new Error(`Temurin respondió HTTP ${respuesta.status} al solicitar ${tipoRuntime.toUpperCase()}.`);
    const longitud = Number(respuesta.headers.get('content-length'));
    if (Number.isFinite(longitud) && longitud > 400 * 1024 * 1024) throw new Error('El runtime de Java excede el tamaño seguro.');
    const archivo = Buffer.from(await respuesta.arrayBuffer());
    if (!archivo.length || archivo.length > 400 * 1024 * 1024) throw new Error('La descarga del runtime de Java es inválida.');

    const zip = new AdmZip(archivo);
    const entradaJava = zip.getEntries().find(entrada => /(^|\/)bin\/javaw\.exe$/i.test(entrada.entryName));
    if (!entradaJava) throw new Error('El paquete de Temurin no contiene javaw.exe.');
    const indiceBin = entradaJava.entryName.toLowerCase().lastIndexOf('bin/javaw.exe');
    const prefijo = entradaJava.entryName.slice(0, indiceBin);
    const entradas = zip.getEntries().filter(entrada => entrada.entryName.startsWith(prefijo));
    if (!entradas.length || entradas.length > 10000) throw new Error('El paquete de Temurin no es válido.');

    await fs.rm(temporal, { recursive: true, force: true });
    await fs.mkdir(temporal, { recursive: true });
    let procesadas = 0;
    for (const entrada of entradas) {
      if (entrada.isDirectory) continue;
      const relativa = entrada.entryName.slice(prefijo.length).replace(/\\/g, '/');
      const destinoSeguro = rutaSeguraEnDirectorio(temporal, relativa);
      await fs.mkdir(path.dirname(destinoSeguro), { recursive: true });
      await fs.writeFile(destinoSeguro, entrada.getData());
      procesadas += 1;
      if (procesadas % 50 === 0) {
        enviarProgresoJuego({ estado: 'descargando', mensaje: `PREPARANDO JAVA ${versionJava}...`, porcentaje: Math.min(99, Math.round((procesadas / entradas.length) * 100)) });
      }
    }

    const comprobacion = obtenerVersionJava(path.join(temporal, 'bin', 'javaw.exe'));
    if (!comprobacion || comprobacion.mayor < versionJava) throw new Error(`Temurin no instaló una versión compatible de Java ${versionJava}.`);
    await fs.rm(destino, { recursive: true, force: true });
    await fs.rename(temporal, destino);
    enviarProgresoJuego({ estado: 'descargando', mensaje: `JAVA ${versionJava} LISTO`, porcentaje: 100 });
    return { ...comprobacion, ejecutable: path.join(destino, 'bin', 'javaw.exe') };
  } catch (error) {
    await fs.rm(temporal, { recursive: true, force: true });
    throw new Error(`No se pudo preparar Java ${versionJava}: ${error.message}`);
  } finally {
    clearTimeout(temporizador);
  }
}

async function resolverJavaParaMinecraft(versionMinecraft) {
  const versionMinima = versionJavaMinimaParaMinecraft(versionMinecraft);
  const instalada = resolverJavaInstalada(versionMinima);
  if (instalada) {
    console.info(`[Bardo] Java ${instalada.version} seleccionado para Minecraft ${versionMinecraft}.`);
    return instalada;
  }

  if (!descargasJavaEnCurso.has(versionMinima)) {
    const tarea = descargarRuntimeTemurin(versionMinima).finally(() => descargasJavaEnCurso.delete(versionMinima));
    descargasJavaEnCurso.set(versionMinima, tarea);
  }
  const java = await descargasJavaEnCurso.get(versionMinima);
  console.info(`[Bardo] Java portable ${java.version} preparado para Minecraft ${versionMinecraft}.`);
  return java;
}

async function descargarJson(url, mensajeError) {
  const controlador = new AbortController();
  const temporizador = setTimeout(() => controlador.abort(), 15000);
  try {
    const respuesta = await fetch(url, {
      signal: controlador.signal,
      headers: { Accept: 'application/json' }
    });
    if (!respuesta.ok) throw new Error(`HTTP ${respuesta.status}`);
    return await respuesta.json();
  } catch (error) {
    throw new Error(`${mensajeError}: ${error.message}`);
  } finally {
    clearTimeout(temporizador);
  }
}

async function materializarPerfilLoader(runtime, versionMinecraft, perfil, nombreLoader) {
  const idPerfil = typeof perfil?.id === 'string' ? perfil.id : '';
  if (!/^[A-Za-z0-9._-]+$/.test(idPerfil) || perfil.inheritsFrom !== versionMinecraft) {
    throw new Error('El perfil recibido de ' + nombreLoader + ' no es válido para esta versión de Minecraft.');
  }
  const archivoBase = path.join(runtime, 'versions', versionMinecraft, versionMinecraft + '.json');
  let base;
  try { base = JSON.parse(await fs.readFile(archivoBase, 'utf8')); }
  catch { throw new Error('No se encontró el perfil base de Minecraft ' + versionMinecraft + '.'); }
  const mezclarArgumentos = clave => [
    ...(Array.isArray(base.arguments?.[clave]) ? base.arguments[clave] : []),
    ...(Array.isArray(perfil.arguments?.[clave]) ? perfil.arguments[clave] : [])
  ];
  const perfilMaterializado = {
    ...base, ...perfil, id: idPerfil, inheritsFrom: undefined,
    libraries: [...(base.libraries || []), ...(perfil.libraries || [])],
    arguments: { game: mezclarArgumentos('game'), jvm: mezclarArgumentos('jvm') }
  };
  const carpetaPerfil = path.join(runtime, 'versions', idPerfil);
  await fs.mkdir(carpetaPerfil, { recursive: true });
  await fs.writeFile(path.join(carpetaPerfil, idPerfil + '.json'), JSON.stringify(perfilMaterializado, null, 2), 'utf8');
  return { number: idPerfil, type: 'release', custom: idPerfil, idPerfil };
}

async function prepararPerfilFabric(runtime, versionMinecraft, versionSolicitada = '') {
  const cargadores = await descargarJson(
    URL_META_FABRIC + '/' + encodeURIComponent(versionMinecraft),
    'No se pudo consultar Fabric para Minecraft ' + versionMinecraft
  );
  const seleccion = Array.isArray(cargadores)
    ? (versionSolicitada
      ? cargadores.find(entrada => entrada?.loader?.version === versionSolicitada)
      : cargadores.find(entrada => entrada?.loader?.stable === true && typeof entrada.loader.version === 'string'))
    : null;
  const versionLoader = seleccion?.loader?.version;
  if (!versionLoader || !/^[A-Za-z0-9._-]+$/.test(versionLoader)) {
    throw new Error(versionSolicitada
      ? `Fabric ${versionSolicitada} no está disponible para Minecraft ${versionMinecraft}.`
      : `Fabric no ofrece un Loader estable para Minecraft ${versionMinecraft}.`);
  }

  const perfil = await descargarJson(
    URL_META_FABRIC + '/' + encodeURIComponent(versionMinecraft) + '/' + encodeURIComponent(versionLoader) + '/profile/json',
    'No se pudo descargar el perfil de Fabric'
  );
  return { ...await materializarPerfilLoader(runtime, versionMinecraft, perfil, 'Fabric'), versionLoader };
}

async function prepararPerfilQuilt(runtime, versionMinecraft, versionSolicitada) {
  if (!versionSolicitada || !/^[A-Za-z0-9._-]+$/.test(versionSolicitada)) throw new Error('El manifiesto no indica una versión válida de Quilt.');
  const perfil = await descargarJson(
    URL_META_QUILT + '/' + encodeURIComponent(versionMinecraft) + '/' + encodeURIComponent(versionSolicitada) + '/profile/json',
    'No se pudo descargar el perfil de Quilt'
  );
  return { ...await materializarPerfilLoader(runtime, versionMinecraft, perfil, 'Quilt'), versionLoader: versionSolicitada };
}

async function prepararInstaladorForge(runtime, versionMinecraft, versionLoader) {
  if (!versionLoader || !/^[A-Za-z0-9._-]+$/.test(versionLoader)) throw new Error('El manifiesto no indica una versión válida de Forge.');
  const versionForge = versionMinecraft + '-' + versionLoader;
  const archivo = path.join(runtime, 'forge-installers', 'forge-' + versionForge + '-installer.jar');
  try { await fs.access(archivo); return archivo; } catch {}
  const url = 'https://maven.minecraftforge.net/net/minecraftforge/forge/' + encodeURIComponent(versionForge) + '/forge-' + encodeURIComponent(versionForge) + '-installer.jar';
  const datos = await descargarBufferSeguro(url, 'No se pudo descargar Forge ' + versionForge);
  await fs.mkdir(path.dirname(archivo), { recursive: true });
  await fs.writeFile(archivo, datos);
  return archivo;
}

async function prepararLoaderDeInstancia(instancia, runtime) {
  const versionVanilla = { number: instancia.versionMinecraft, type: 'release' };
  const jarVanilla = path.join(runtime, 'versions', instancia.versionMinecraft, `${instancia.versionMinecraft}.jar`);

  if (instancia.cargadorMods === 'vanilla') {
    return { version: versionVanilla, nombre: 'VANILLA' };
  }

  if (instancia.cargadorMods === 'fabric') {
    return {
      version: await prepararPerfilFabric(runtime, instancia.versionMinecraft, instancia.versionLoader),
      minecraftJar: jarVanilla,
      nombre: 'FABRIC'
    };
  }

  if (instancia.cargadorMods === 'quilt') {
    return {
      version: await prepararPerfilQuilt(runtime, instancia.versionMinecraft, instancia.versionLoader),
      minecraftJar: jarVanilla,
      nombre: 'QUILT'
    };
  }

  if (instancia.cargadorMods === 'forge') {
    return {
      version: versionVanilla,
      forge: await prepararInstaladorForge(runtime, instancia.versionMinecraft, instancia.versionLoader),
      nombre: 'FORGE'
    };
  }

  // NeoForge no usa el instalador de Forge. No intentamos reutilizarlo para no
  // generar una instancia a medio instalar: el manifiesto deberá publicar un
  // perfil/instalador NeoForge compatible antes de habilitar este camino.
  if (instancia.cargadorMods === 'neoforge') {
    throw new Error('NeoForge aún no tiene un instalador compatible publicado para Bardo Client. Usa una instancia Fabric, Quilt, Forge o Vanilla.');
  }

  throw new Error(`El cargador ${instancia.cargadorMods} no es compatible con esta versión del launcher.`);
}

async function registrarDiagnosticoJuego(instanciaId, mensaje) {
  const rutaLog = path.join(app.getPath('userData'), 'instances', instanciaId, 'launcher.log');
  const seguro = String(mensaje).replace(/--accessToken\s+\S+/gi, '--accessToken [oculto]');
  await fs.appendFile(rutaLog, `[${new Date().toISOString()}] ${seguro}\n`, 'utf8');
}

async function repararArchivosCliente() {
  if (juegoEnCurso || instalacionEnCurso) throw new Error('Cierra el juego o espera a que termine la instalación antes de reparar.');

  const runtime = path.join(app.getPath('userData'), 'runtime');
  const instances = path.join(app.getPath('userData'), 'instances');
  await fs.rm(runtime, { recursive: true, force: true });

  let entradas = [];
  try {
    entradas = await fs.readdir(instances, { withFileTypes: true });
  } catch (error) {
    if (error.code !== 'ENOENT') throw error;
  }
  await Promise.all(entradas
    .filter(entrada => entrada.isDirectory())
    .map(entrada => fs.rm(path.join(instances, entrada.name, 'estado-instalacion.json'), { force: true })));

  return { ok: true };
}

ipcMain.handle('cliente:reparar-archivos', async () => {
  try {
    return await repararArchivosCliente();
  } catch (error) {
    console.error('[Bardo] Error al reparar archivos:', error);
    return { ok: false, error: error.message || 'No se pudieron reparar los archivos.' };
  }
});

async function descargarRecursosConMclc({ instancia, config, java, runtime, gameDirectory, version, minecraftJar, forge }) {
  const launcher = new Client();
  launcher.startMinecraft = () => ({ pid: null, instalacion: true });
  launcher.on('progress', progreso => {
    enviarProgresoJuego({
      estado: 'descargando',
      mensaje: `DESCARGANDO ${String(progreso?.type || 'ARCHIVOS').toUpperCase()}...`,
      porcentaje: porcentajeDeProgreso(progreso)
    });
  });
  launcher.on('debug', mensaje => {
    registrarDiagnosticoJuego(instancia.id, mensaje).catch(() => undefined);
    enviarProgresoJuego({ estado: 'preparando', mensaje: 'PREPARANDO ARCHIVOS DEL JUEGO...' });
  });

  const resultado = await launcher.launch({
    authorization: await Authenticator.getAuth(config.nick),
    root: runtime,
    version,
    memory: opcionesMemoriaMclc(config.ram),
    javaPath: java.ejecutable,
    ...(forge ? { forge } : {}),
    overrides: { gameDirectory, ...(minecraftJar ? { minecraftJar } : {}) }
  });
  if (!resultado?.instalacion) throw new Error('No se pudieron descargar los recursos de Minecraft.');
}

ipcMain.handle('instancia:verificar-estado', async (_evento, datos = {}) => {
  try {
    const instancia = normalizarInstanciaParaLanzamiento(datos.instancia || datos);
    return await leerEstadoInstalacion(instancia);
  } catch (error) {
    return { estado: 'no-instalado', error: error.message || 'Instancia inválida.' };
  }
});

ipcMain.handle('instancia:instalar', async (_evento, datos = {}) => {
  if (juegoEnCurso || instalacionEnCurso) return { ok: false, error: 'Ya hay una instalación o un juego en curso.' };

  try {
    const instancia = normalizarInstanciaParaLanzamiento(datos.instancia);
    const config = await leerConfig();
    if (!config.nick) throw new Error('Debes iniciar sesión antes de instalar la instancia.');

    const runtime = path.join(app.getPath('userData'), 'runtime');
    const gameDirectory = path.join(rutaInstancia(instancia.id), '.minecraft');
    await fs.mkdir(gameDirectory, { recursive: true });
    instalacionEnCurso = true;
    enviarProgresoJuego({ estado: 'preparando', mensaje: 'PREPARANDO INSTALACIÓN...' });
    const java = await resolverJavaParaMinecraft(instancia.versionMinecraft);

    await descargarRecursosConMclc({
      instancia,
      config,
      java,
      runtime,
      gameDirectory,
      version: { number: instancia.versionMinecraft, type: 'release' }
    });

    if (instancia.cargadorMods !== 'vanilla') {
      const loader = await prepararLoaderDeInstancia(instancia, runtime);
      enviarProgresoJuego({ estado: 'preparando', mensaje: `INSTALANDO ${loader.nombre}...` });
      await descargarRecursosConMclc({
        instancia,
        config,
        java,
        runtime,
        gameDirectory,
        version: loader.version,
        minecraftJar: loader.minecraftJar,
        forge: loader.forge
      });
    }

    await aplicarOverridesDeInstancia(instancia, gameDirectory);
    await sincronizarModsDeInstancia(instancia, gameDirectory);
    await guardarEstadoInstalacion(instancia);
    await escribirInfoInstancia(instancia);
    instalacionEnCurso = false;
    enviarProgresoJuego({ estado: 'instalado', mensaje: 'JUGAR' });
    return { ok: true, estado: 'listo' };
  } catch (error) {
    instalacionEnCurso = false;
    console.error('[Bardo] Error al instalar la instancia:', error);
    enviarProgresoJuego({ estado: 'error', mensaje: 'NO SE PUDO INSTALAR.' });
    return { ok: false, error: error.message || 'No se pudo instalar la instancia.' };
  }
});

ipcMain.handle('juego:lanzar', async (_evento, datos = {}) => {
  if (juegoEnCurso) return { ok: false, error: 'Ya hay un juego iniciándose o en ejecución.' };

  try {
    const instancia = normalizarInstanciaParaLanzamiento(datos.instancia);
    const config = await leerConfig();
    if (!config.nick) throw new Error('Debes iniciar sesión antes de lanzar el juego.');
    const estadoInstalacion = await leerEstadoInstalacion(instancia);
    if (estadoInstalacion.estado !== 'listo') {
      throw new Error('La instancia debe instalarse o actualizarse antes de jugar.');
    }

    const ramSolicitada = Number(datos.ram ?? config.ram);
    const ram = Number.isFinite(ramSolicitada) && ramSolicitada >= RAM_MINIMA_GB && ramSolicitada <= obtenerLimiteRamRecomendado()
      ? ramSolicitada
      : config.ram;
    const runtime = path.join(app.getPath('userData'), 'runtime');
    const gameDirectory = path.join(app.getPath('userData'), 'instances', instancia.id, '.minecraft');

    await fs.mkdir(runtime, { recursive: true });
    await fs.mkdir(gameDirectory, { recursive: true });

    juegoEnCurso = true;
    enviarProgresoJuego({ estado: 'preparando', mensaje: 'PREPARANDO JUEGO...' });
    const java = await resolverJavaParaMinecraft(instancia.versionMinecraft);

    const loader = await prepararLoaderDeInstancia(instancia, runtime);
    const version = loader.version;
    if (instancia.cargadorMods !== 'vanilla') {
      enviarProgresoJuego({ estado: 'preparando', mensaje: `${loader.nombre} PREPARADO. INICIANDO JUEGO...` });
    }

    const launcher = new Client();
    let ultimoDiagnostico = '';
    let procesoConfirmado = false;
    const registrarSalida = mensaje => {
      ultimoDiagnostico = String(mensaje).slice(-2000);
      registrarDiagnosticoJuego(instancia.id, mensaje).catch(error => {
        console.warn('[Bardo] No se pudo escribir el diagnostico del juego:', error.message);
      });
    };
    launcher.on('progress', progreso => {
      enviarProgresoJuego({
        estado: 'descargando',
        mensaje: `DESCARGANDO ${String(progreso?.type || 'ARCHIVOS').toUpperCase()}...`,
        porcentaje: porcentajeDeProgreso(progreso)
      });
    });
    launcher.on('debug', mensaje => {
      registrarSalida(mensaje);
      console.info('[MCLC]', String(mensaje).replace(/--accessToken\s+\S+/gi, '--accessToken [oculto]'));
      enviarProgresoJuego({ estado: 'preparando', mensaje: 'PREPARANDO ARCHIVOS DEL JUEGO...' });
    });
    const confirmarProcesoIniciado = () => {
      if (procesoConfirmado) return;
      procesoConfirmado = true;
      enviarProgresoJuego({ estado: 'iniciado', mensaje: 'EN EJECUCIÓN' });
    };
    launcher.on('data', mensaje => {
      registrarSalida(mensaje);
      confirmarProcesoIniciado();
    });
    launcher.on('close', codigo => {
      juegoEnCurso = false;
      if (codigo === 0) {
        enviarProgresoJuego({ estado: 'cerrado', codigo, mensaje: 'JUGAR' });
      } else {
        enviarProgresoJuego({
          estado: 'error',
          codigo,
          mensaje: 'EL JUEGO SE CERRO CON ERROR.',
          diagnostico: ultimoDiagnostico
        });
      }
    });

    const authorization = await obtenerAutorizacionDeJuego(config);
    const proceso = await launcher.launch({
      authorization,
      root: runtime,
      version,
      memory: opcionesMemoriaMclc(ram),
      window: { fullscreen: config.fullscreen },
      javaPath: java.ejecutable,
      ...(loader.forge ? { forge: loader.forge } : {}),
      overrides: {
        gameDirectory,
        ...(loader.minecraftJar ? { minecraftJar: loader.minecraftJar } : {})
      }
    });

    if (!proceso) {
      juegoEnCurso = false;
      enviarProgresoJuego({ estado: 'error', mensaje: 'NO SE PUDO INICIAR EL JUEGO.' });
      return { ok: false, error: 'Minecraft no pudo iniciarse. Revisa Java y la consola del launcher.' };
    }

    // Respaldo: spawn exitoso ya confirma que Java abrió el proceso, incluso si
    // todavía no escribió una línea en stdout/stderr.
    confirmarProcesoIniciado();
    return { ok: true, pid: proceso.pid, instanciaId: instancia.id, cargadorMods: instancia.cargadorMods };
  } catch (error) {
    juegoEnCurso = false;
    console.error('[Bardo] Error al lanzar Minecraft:', error);
    enviarProgresoJuego({ estado: 'error', mensaje: 'NO SE PUDO INICIAR EL JUEGO.' });
    return { ok: false, error: error.message || 'No se pudo iniciar el juego.' };
  }
});

function crearVentanaPrincipal() {
  ventanaPrincipal = new BrowserWindow({
    width: 1000, height: 600,
    minWidth: 1000, minHeight: 600,
    resizable: true, maximizable: true, title: 'Bardo Client',
    webPreferences: {
      preload: path.join(__dirname, 'preload.js'),
      contextIsolation: true, nodeIntegration: false, sandbox: true
    }
  });
  ventanaPrincipal.setAspectRatio(1000 / 600);
  Menu.setApplicationMenu(null);
  ventanaPrincipal.webContents.setWindowOpenHandler(() => ({ action: 'deny' }));
  ventanaPrincipal.webContents.on('page-title-updated', evento => evento.preventDefault());
  ventanaPrincipal.on('closed', () => { ventanaPrincipal = null; });
  ventanaPrincipal.loadFile(RUTA_INICIAL);
}

app.whenReady().then(async () => {
  await prepararAlmacenamiento();
  crearVentanaPrincipal();
  app.on('activate', () => { if (BrowserWindow.getAllWindows().length === 0) crearVentanaPrincipal(); });
});
app.on('window-all-closed', () => { if (process.platform !== 'darwin') app.quit(); });
