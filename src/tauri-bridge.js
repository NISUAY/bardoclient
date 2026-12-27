(() => {
  'use strict';

  const tauri = window.__TAURI__;
  if (!tauri?.core?.invoke) {
    console.error('[Bardo] Tauri no está disponible.');
    return;
  }

  const invoke = (command, args) => tauri.core.invoke(command, args);

  const electronAPI = Object.freeze({
    guardarNick: nick => invoke('config_guardar_nick', { nick }),
    guardarRam: ram => invoke('config_guardar_ram', { ram }),
    obtenerAjustes: () => invoke('config_obtener_ajustes'),
    guardarFullscreen: fullscreen => invoke('config_guardar_fullscreen', { fullscreen }),
    repararArchivosCliente: () => invoke('cliente_reparar_archivos'),
    obtenerPerfil: () => invoke('config_obtener_perfil'),
    leerPizarraRemota: () => invoke('pizarra_leer_remota'),
    verificarEstadoInstancia: instancia =>
      invoke('instancia_verificar_estado', { datos: { instancia } }),
    instalarInstancia: datos =>
      invoke('instancia_instalar', { datos }),
    lanzarJuego: datos =>
      invoke('juego_lanzar', { datos }),
    onProgresoJuego: callback => {
      if (typeof callback !== 'function' || !tauri.event?.listen) {
        return () => {};
      }
      let activo = true;
      let cancelador = null;

      tauri.event.listen('juego:progreso', evento => {
        if (activo) callback(evento.payload);
      }).then(unlisten => {
        if (activo) cancelador = unlisten;
        else unlisten();
      });

      return () => {
        activo = false;
        if (cancelador) cancelador();
      };
    },
    cerrarSesion: () => invoke('auth_cerrar_sesion'),
    iniciarLoginMicrosoft: () => invoke('auth_microsoft')
  });

  window.electronAPI = electronAPI;
  window.bardo = electronAPI;
})();
